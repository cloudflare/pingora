// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Implement [BackgroundService] for [LoadBalancer]

use std::future::Future;
use std::time::{Duration, Instant};

use super::{BackendIter, BackendSelection, HealthCheckService, LoadBalancer, LoadBalancerGroup};
use async_trait::async_trait;
use pingora_core::{
    server::ShutdownWatch,
    services::{background::BackgroundService, ServiceReadyNotifier},
};

/// Why a [`ShutdownWatch`] woke a service loop.
enum WatchChange {
    /// Shutdown was signaled.
    ShuttingDown,
    /// The watch changed to a non-shutdown value. Nothing needs to stop.
    Spurious,
    /// Every sender was dropped, so shutdown can never be signaled from here.
    ///
    /// Distinct from [`WatchChange::ShuttingDown`] on purpose. Treating a
    /// dropped sender as shutdown would make a service abandon work that
    /// nothing is ever going to ask it to stop doing.
    Closed,
}

/// Await the next change to `shutdown` and classify it.
async fn shutdown_changed(shutdown: &mut ShutdownWatch) -> WatchChange {
    match shutdown.changed().await {
        // Read the latest value rather than the one that triggered the change,
        // so a `false` immediately followed by a `true` still stops the service.
        Ok(()) if *shutdown.borrow() => WatchChange::ShuttingDown,
        Ok(()) => WatchChange::Spurious,
        Err(_) => WatchChange::Closed,
    }
}

/// The outcome of racing a unit of background work against shutdown.
///
/// Returned by [`race_shutdown`]. Matching this exhaustively keeps each service
/// loop explicit about both outcomes.
enum Raced<T> {
    /// The work ran to completion, yielding its output.
    Completed(T),
    /// Shutdown was signaled. The work was dropped mid-flight and the service
    /// loop should return.
    ShuttingDown,
}

/// Run `work`, returning early if shutdown is signaled.
///
/// Shutdown is polled first, but [`tokio::sync::watch::Receiver::changed`] only
/// reports versions this receiver has not already seen, so callers must check
/// `*shutdown.borrow()` themselves as well.
///
/// A shutdown drops `work` mid-flight, cancelling an in-flight discovery or
/// health check. Any other outcome resumes the *same* `work` future rather than
/// restarting it, so repeated watch changes can neither starve it nor repeat
/// effects it already applied.
async fn race_shutdown<F: Future>(shutdown: &mut ShutdownWatch, work: F) -> Raced<F::Output> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            change = shutdown_changed(&mut *shutdown) => match change {
                WatchChange::ShuttingDown => return Raced::ShuttingDown,
                WatchChange::Spurious => continue,
                // Nothing can signal shutdown any more, so stop racing
                // altogether and let the work finish.
                WatchChange::Closed => break,
            },
            output = &mut work => return Raced::Completed(output),
        }
    }
    Raced::Completed(work.await)
}

/// Timing state shared by update and health-check loops.
struct TaskSchedule {
    frequency: Option<Duration>,
    next: Option<Instant>,
}

/// The independently optional tasks run by a background service.
struct BackgroundSchedule {
    update: Option<TaskSchedule>,
    health_check: Option<TaskSchedule>,
}

impl TaskSchedule {
    fn new(frequency: Option<Duration>, now: Instant) -> Self {
        Self {
            frequency,
            next: Some(now),
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        self.next.is_some_and(|next| next <= now)
    }

    fn finished_at(&mut self, base: Instant) {
        self.next = self.frequency.map(|frequency| base + frequency);
    }

    fn retry_at(&mut self, at: Instant) {
        self.next = Some(at);
    }

    fn next(&self) -> Option<Instant> {
        self.next
    }

    fn is_once(&self) -> bool {
        self.frequency.is_none()
    }
}

impl BackgroundSchedule {
    // 136 years, used when no scheduled work remains but another event can wake the service.
    const NEVER: Duration = Duration::from_secs(u32::MAX as u64);

    fn new(
        update_frequency: Option<Option<Duration>>,
        health_check_frequency: Option<Option<Duration>>,
        now: Instant,
    ) -> Self {
        Self {
            update: update_frequency.map(|frequency| TaskSchedule::new(frequency, now)),
            health_check: health_check_frequency.map(|frequency| TaskSchedule::new(frequency, now)),
        }
    }

    fn update_is_due(&self, now: Instant) -> bool {
        self.update
            .as_ref()
            .is_some_and(|schedule| schedule.is_due(now))
    }

    fn health_check_is_due(&self, now: Instant) -> bool {
        self.health_check
            .as_ref()
            .is_some_and(|schedule| schedule.is_due(now))
    }

    fn update_finished_at(&mut self, base: Instant) {
        if let Some(schedule) = self.update.as_mut() {
            schedule.finished_at(base);
        }
    }

    /// Reschedule a failed one-shot update, which would otherwise never run
    /// again. Returns whether a retry was scheduled. Periodic updates already
    /// run again at their next interval, so this leaves them alone.
    ///
    /// A one-shot health check that has not run yet is deferred to the same
    /// instant. It must not spend its only pass on the membership from before
    /// discovery has succeeded, or the backends it finds would never be checked.
    fn retry_one_shot_update(&mut self, at: Instant) -> bool {
        match self.update.as_mut() {
            Some(schedule) if schedule.is_once() => {
                schedule.retry_at(at);
            }
            _ => return false,
        }
        if let Some(health_check) = self.health_check.as_mut() {
            if health_check.is_once() && health_check.next().is_some() {
                health_check.retry_at(at);
            }
        }
        true
    }

    fn health_check_finished_at(&mut self, base: Instant) {
        if let Some(schedule) = self.health_check.as_mut() {
            schedule.finished_at(base);
        }
    }

    fn next_scheduled(&self) -> Option<Instant> {
        self.update
            .iter()
            .chain(self.health_check.iter())
            .filter_map(TaskSchedule::next)
            .min()
    }

    fn next(&self, now: Instant) -> Instant {
        self.next_scheduled().unwrap_or(now + Self::NEVER)
    }

    fn next_health_check(&self) -> Option<Instant> {
        self.health_check.as_ref().and_then(TaskSchedule::next)
    }

    fn health_check_is_once(&self) -> bool {
        self.health_check
            .as_ref()
            .is_some_and(TaskSchedule::is_once)
    }

    fn is_idle(&self) -> bool {
        self.next_scheduled().is_none()
    }
}

impl<S: Send + Sync + BackendSelection + 'static> LoadBalancer<S>
where
    S::Iter: BackendIter,
{
    pub async fn run(
        &self,
        mut shutdown: ShutdownWatch,
        mut ready_opt: Option<ServiceReadyNotifier>,
    ) -> () {
        let mut now = Instant::now();
        let mut schedule = BackgroundSchedule::new(
            Some(self.update_frequency),
            // Private views schedule probes here. Shared views are probed once by
            // their registry's HealthCheckService.
            self.backends
                .owns_health_checks()
                .then_some(self.health_check_frequency),
            now,
        );
        loop {
            if *shutdown.borrow() {
                return;
            }

            if schedule.update_is_due(now) {
                // TODO: log err
                match race_shutdown(&mut shutdown, self.update()).await {
                    Raced::ShuttingDown => return,
                    Raced::Completed(_) => schedule.update_finished_at(now),
                }
            }

            // After the first update, discovery and selection setup will be
            // done, so dependent services can start receiving traffic.
            if let Some(ready) = ready_opt.take() {
                ServiceReadyNotifier::notify_ready(ready)
            }

            if schedule.health_check_is_due(now) {
                let health_check = self.backends.run_health_check(self.parallel_health_check);
                match race_shutdown(&mut shutdown, health_check).await {
                    Raced::ShuttingDown => return,
                    Raced::Completed(()) => schedule.health_check_finished_at(now),
                }
            }

            if schedule.is_idle() {
                return;
            }
            let to_wake = schedule.next(now);
            match race_shutdown(&mut shutdown, tokio::time::sleep_until(to_wake.into())).await {
                Raced::ShuttingDown => return,
                Raced::Completed(()) => {}
            }
            now = Instant::now();
        }
    }
}

/// Implement [BackgroundService] for [LoadBalancer]. For backward-compatibility
/// reasons, we implement both the `start` and `start_with_ready_notifier`
/// methods.
#[async_trait]
impl<S: Send + Sync + BackendSelection + 'static> BackgroundService for LoadBalancer<S>
where
    S::Iter: BackendIter,
{
    async fn start_with_ready_notifier(
        &self,
        shutdown: pingora_core::server::ShutdownWatch,
        ready: ServiceReadyNotifier,
    ) -> () {
        self.run(shutdown, Some(ready)).await
    }

    async fn start(&self, shutdown: pingora_core::server::ShutdownWatch) -> () {
        self.run(shutdown, None).await
    }
}

/// The first delay before retrying a failed one-shot group update.
const INITIAL_ONE_SHOT_UPDATE_RETRY_BACKOFF: Duration = Duration::from_millis(100);
/// The longest delay between retries of a failed one-shot group update.
const MAX_ONE_SHOT_UPDATE_RETRY_BACKOFF: Duration = Duration::from_secs(30);

impl<S: Send + Sync + BackendSelection + 'static> LoadBalancerGroup<S>
where
    S::Config: 'static,
    S::Iter: BackendIter,
{
    /// Run discovery, selector rebuilds, and privately managed health checks
    /// until shutdown.
    pub async fn run(
        &self,
        mut shutdown: pingora_core::server::ShutdownWatch,
        mut ready_opt: Option<ServiceReadyNotifier>,
    ) {
        let mut now = Instant::now();
        let mut schedule = BackgroundSchedule::new(
            Some(self.update_frequency),
            // Private groups schedule probes here. Shared groups only consume the
            // health state maintained by their registry's HealthCheckService.
            self.backends()
                .owns_health_checks()
                .then_some(self.health_check_frequency),
            now,
        );
        let mut ready_generation = None;
        let mut one_shot_retry_backoff = INITIAL_ONE_SHOT_UPDATE_RETRY_BACKOFF;

        loop {
            if *shutdown.borrow() {
                return;
            }

            if schedule.update_is_due(now) {
                match race_shutdown(&mut shutdown, self.update()).await {
                    Raced::ShuttingDown => return,
                    Raced::Completed(Ok(())) => {
                        // Until readiness is signaled, always target the latest
                        // backend generation. Pinning to the first successful
                        // update would let a burst of updates satisfy readiness
                        // with selectors that are already stale relative to the
                        // current membership.
                        if ready_opt.is_some() {
                            ready_generation = Some(self.backend_generation());
                        }
                        schedule.update_finished_at(now);
                    }
                    Raced::Completed(Err(error)) => {
                        // One-shot discovery has no next interval. Without a
                        // retry, a single transient failure would leave the
                        // group with no backends, and a pending readiness
                        // notification would never be sent.
                        if schedule.retry_one_shot_update(Instant::now() + one_shot_retry_backoff) {
                            log::error!(
                                "load balancer group update failed, retrying in {:?}: {error}",
                                one_shot_retry_backoff
                            );
                            one_shot_retry_backoff =
                                (one_shot_retry_backoff * 2).min(MAX_ONE_SHOT_UPDATE_RETRY_BACKOFF);
                        } else {
                            log::error!("load balancer group update failed: {error}");
                            schedule.update_finished_at(now);
                        }
                    }
                }
            }

            if ready_generation.is_some_and(|generation| self.selectors_ready_for(generation)) {
                if let Some(ready) = ready_opt.take() {
                    // Every selector reached the target generation, so dependent
                    // services can start receiving traffic.
                    ServiceReadyNotifier::notify_ready(ready)
                }
            }

            if schedule.health_check_is_due(now) {
                let health_check = self.backends().run_health_check(self.parallel_health_check);
                match race_shutdown(&mut shutdown, health_check).await {
                    Raced::ShuttingDown => return,
                    Raced::Completed(()) => schedule.health_check_finished_at(now),
                }
            }

            // Discovery and health checks have independent schedules. One-shot
            // discovery can still feed recurring checks over its last membership.
            if ready_opt.is_none() && schedule.is_idle() {
                // No readiness notification or periodic work remains.
                // Any queued selector rebuilds finish independently.
                return;
            }

            let to_wake = schedule.next(now);
            // Selector completion may satisfy startup readiness before the next
            // scheduled task. After readiness, rebuilds no longer wake this loop.
            let wake = async {
                tokio::select! {
                    _ = tokio::time::sleep_until(to_wake.into()) => {}
                    _ = self.rebuild_notified(), if ready_opt.is_some() => {} // re-trigger loop to notify waiters
                }
            };
            match race_shutdown(&mut shutdown, wake).await {
                Raced::ShuttingDown => return,
                Raced::Completed(()) => {}
            }
            now = Instant::now();
        }
    }
}

#[async_trait]
impl<S: Send + Sync + BackendSelection + 'static> BackgroundService for LoadBalancerGroup<S>
where
    S::Config: 'static,
    S::Iter: BackendIter,
{
    async fn start_with_ready_notifier(
        &self,
        shutdown: pingora_core::server::ShutdownWatch,
        ready: ServiceReadyNotifier,
    ) {
        self.run(shutdown, Some(ready)).await
    }

    async fn start(&self, shutdown: pingora_core::server::ShutdownWatch) {
        self.run(shutdown, None).await
    }
}

impl HealthCheckService {
    /// Run health checks for the shared registry until shutdown.
    pub async fn run(
        &self,
        mut shutdown: pingora_core::server::ShutdownWatch,
        mut ready_opt: Option<ServiceReadyNotifier>,
    ) {
        if !self.registry.has_health_check() {
            log::error!("HealthCheckService requires a configured HealthRegistry health check");
            // Keep the notifier alive so dependents cannot observe a false-ready
            // signal from its Drop implementation. A non-shutdown change must
            // not release it early; a closed watch has no server left to
            // mislead, so parking on it would only leak this task.
            if ready_opt.is_some() && !*shutdown.borrow() {
                while let WatchChange::Spurious = shutdown_changed(&mut shutdown).await {}
            }
            return;
        }

        let mut schedule =
            BackgroundSchedule::new(None, Some(self.health_check_frequency), Instant::now());
        loop {
            if *shutdown.borrow() {
                return;
            }

            // One-shot mode (no frequency) runs a single pass and returns, so it
            // must observe at least one target first. Otherwise it would check
            // an empty registry, signal ready, and never look at targets
            // published afterwards. Periodic mode instead signals ready eagerly
            // and relies on later passes to pick up newly published targets.
            if schedule.health_check_is_once() && self.registry.target_count() == 0 {
                match race_shutdown(&mut shutdown, self.registry.wait_for_targets()).await {
                    Raced::ShuttingDown => return,
                    Raced::Completed(()) => {}
                }
                // A shutdown already observed by an earlier `changed()` will not
                // wake the race above, so re-check the current value before
                // starting a pass.
                if *shutdown.borrow() {
                    return;
                }
            }

            let health_check = self.registry.run_health_check(self.parallel_health_check);
            match race_shutdown(&mut shutdown, health_check).await {
                Raced::ShuttingDown => return,
                Raced::Completed(()) => {
                    if let Some(ready) = ready_opt.take() {
                        // The initial health pass completed, so services depending on
                        // this registry can start receiving traffic.
                        ServiceReadyNotifier::notify_ready(ready);
                    }
                    schedule.health_check_finished_at(Instant::now());
                }
            }

            let Some(next_health_check) = schedule.next_health_check() else {
                // no more checks
                return;
            };
            loop {
                let has_targets = self.registry.target_count() > 0;
                // `true` means the next pass is due; a view removal only
                // re-evaluates whether the registry still has targets.
                let wake = async {
                    tokio::select! {
                        _ = self.registry.wait_for_targets(), if !has_targets => true,
                        _ = tokio::time::sleep_until(next_health_check.into()), if has_targets => true,
                        _ = self.registry.wait_for_view_removal() => false,
                    }
                };
                match race_shutdown(&mut shutdown, wake).await {
                    Raced::ShuttingDown => return,
                    Raced::Completed(true) => break,
                    Raced::Completed(false) => {}
                }
            }
        }
    }
}

#[async_trait]
impl BackgroundService for HealthCheckService {
    async fn start_with_ready_notifier(
        &self,
        shutdown: pingora_core::server::ShutdownWatch,
        ready: ServiceReadyNotifier,
    ) {
        self.run(shutdown, Some(ready)).await
    }

    async fn start(&self, shutdown: pingora_core::server::ShutdownWatch) {
        self.run(shutdown, None).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::future;
    use std::sync::Arc;

    use async_trait::async_trait;
    use pingora_error::Result;
    use tokio::sync::{watch, Notify};

    use super::*;
    use crate::discovery::{ServiceDiscovery, Static};
    use crate::health_check::HealthCheck;
    use crate::selection;
    use crate::{Backend, Backends, HealthRegistry};

    #[test]
    fn schedule_without_tasks_is_idle() {
        let now = Instant::now();
        let mut schedule = BackgroundSchedule::new(None, None, now);

        assert!(!schedule.update_is_due(now));
        assert!(!schedule.health_check_is_due(now));
        schedule.update_finished_at(now);
        schedule.health_check_finished_at(now);
        assert!(schedule.is_idle());
        assert_eq!(schedule.next(now), now + BackgroundSchedule::NEVER);
        assert_eq!(schedule.next_health_check(), None);
        assert!(!schedule.health_check_is_once());
    }

    #[test]
    fn one_time_update_schedule_finishes_after_first_run() {
        let now = Instant::now();
        let mut schedule = BackgroundSchedule::new(Some(None), None, now);

        assert!(schedule.update_is_due(now));
        assert!(!schedule.is_idle());
        schedule.update_finished_at(now);
        assert!(!schedule.update_is_due(now));
        assert!(schedule.is_idle());
        assert_eq!(schedule.next(now), now + BackgroundSchedule::NEVER);
    }

    #[test]
    fn failed_one_time_update_is_rescheduled() {
        let now = Instant::now();
        let retry = now + Duration::from_secs(1);
        let mut schedule = BackgroundSchedule::new(Some(None), None, now);

        assert!(schedule.retry_one_shot_update(retry));
        assert!(!schedule.update_is_due(now));
        assert!(schedule.update_is_due(retry));
        assert!(!schedule.is_idle());
        assert_eq!(schedule.next(now), retry);
    }

    #[test]
    fn failed_one_time_update_defers_pending_one_time_health_check() {
        let now = Instant::now();
        let retry = now + Duration::from_secs(1);
        let mut schedule = BackgroundSchedule::new(Some(None), Some(None), now);

        assert!(schedule.retry_one_shot_update(retry));
        assert!(!schedule.health_check_is_due(now));
        assert!(schedule.health_check_is_due(retry));

        // A periodic health check keeps its own schedule.
        let frequency = Duration::from_secs(5);
        let mut schedule = BackgroundSchedule::new(Some(None), Some(Some(frequency)), now);
        assert!(schedule.retry_one_shot_update(retry));
        assert!(schedule.health_check_is_due(now));

        // A one-time health check that already ran stays finished.
        let mut schedule = BackgroundSchedule::new(Some(None), Some(None), now);
        schedule.health_check_finished_at(now);
        assert!(schedule.retry_one_shot_update(retry));
        assert_eq!(schedule.next_health_check(), None);
    }

    #[test]
    fn failed_periodic_update_is_not_rescheduled_early() {
        let now = Instant::now();
        let mut schedule = BackgroundSchedule::new(Some(Some(Duration::from_secs(10))), None, now);

        assert!(!schedule.retry_one_shot_update(now + Duration::from_secs(1)));
        let mut schedule = BackgroundSchedule::new(None, Some(None), now);
        assert!(!schedule.retry_one_shot_update(now + Duration::from_secs(1)));
    }

    #[test]
    fn periodic_health_check_schedule_tracks_next_pass() {
        let now = Instant::now();
        let frequency = Duration::from_secs(5);
        let mut schedule = BackgroundSchedule::new(None, Some(Some(frequency)), now);

        assert!(schedule.health_check_is_due(now));
        assert!(!schedule.health_check_is_once());
        schedule.health_check_finished_at(now);
        assert!(!schedule.health_check_is_due(now));
        assert!(schedule.health_check_is_due(now + frequency));
        assert!(!schedule.is_idle());
        assert_eq!(schedule.next_health_check(), Some(now + frequency));
    }

    #[test]
    fn one_time_health_check_schedule_finishes_after_first_run() {
        let now = Instant::now();
        let mut schedule = BackgroundSchedule::new(None, Some(None), now);

        assert!(schedule.health_check_is_once());
        assert!(schedule.health_check_is_due(now));
        schedule.health_check_finished_at(now);
        assert!(!schedule.health_check_is_due(now));
        assert_eq!(schedule.next_health_check(), None);
        assert!(schedule.is_idle());
        assert_eq!(schedule.next(now), now + BackgroundSchedule::NEVER);
    }

    #[test]
    fn schedule_uses_earliest_task_deadline() {
        let now = Instant::now();
        let update_frequency = Duration::from_secs(10);
        let health_check_frequency = Duration::from_secs(5);
        let mut schedule = BackgroundSchedule::new(
            Some(Some(update_frequency)),
            Some(Some(health_check_frequency)),
            now,
        );

        schedule.update_finished_at(now);
        schedule.health_check_finished_at(now);
        assert_eq!(schedule.next(now), now + health_check_frequency);
        assert!(!schedule.update_is_due(now + health_check_frequency));
        assert!(schedule.health_check_is_due(now + health_check_frequency));
        assert!(schedule.update_is_due(now + update_frequency));
    }

    struct NotifyingDiscovery {
        notify: Arc<Notify>,
    }

    #[async_trait]
    impl ServiceDiscovery for NotifyingDiscovery {
        async fn discover(&self) -> Result<(BTreeSet<Backend>, HashMap<u64, bool>)> {
            self.notify.notify_one();
            Ok((BTreeSet::new(), HashMap::new()))
        }
    }

    struct PendingDiscovery {
        notify: Arc<Notify>,
    }

    #[async_trait]
    impl ServiceDiscovery for PendingDiscovery {
        async fn discover(&self) -> Result<(BTreeSet<Backend>, HashMap<u64, bool>)> {
            self.notify.notify_one();
            future::pending().await
        }
    }

    struct PendingHealthCheck {
        notify: Arc<Notify>,
        drop_notify: Arc<Notify>,
    }

    #[async_trait]
    impl HealthCheck for PendingHealthCheck {
        async fn check(&self, _target: &Backend) -> Result<()> {
            struct NotifyOnDrop(Arc<Notify>);

            impl Drop for NotifyOnDrop {
                fn drop(&mut self) {
                    self.0.notify_one();
                }
            }

            let _notify_on_drop = NotifyOnDrop(self.drop_notify.clone());
            self.notify.notify_one();
            future::pending().await
        }

        fn health_threshold(&self, _success: bool) -> usize {
            1
        }
    }

    async fn assert_run_exits_on_shutdown(
        lb: LoadBalancer<selection::RoundRobin>,
        notify: Arc<Notify>,
    ) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            lb.run(shutdown_rx, None).await;
        });

        notify.notified().await;
        shutdown_tx.send(true).unwrap();

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("background service should observe shutdown promptly")
            .expect("background service task should not panic");
    }

    #[tokio::test]
    async fn run_returns_when_shutdown_while_sleeping() {
        let notify = Arc::new(Notify::new());
        let discovery = NotifyingDiscovery {
            notify: notify.clone(),
        };
        let mut lb = LoadBalancer::<selection::RoundRobin>::from_backends(Backends::new(Box::new(
            discovery,
        )));
        lb.update_frequency = Some(Duration::from_secs(60));

        assert_run_exits_on_shutdown(lb, notify).await;
    }

    #[tokio::test]
    async fn run_updates_when_no_shutdown_sender_remains() {
        let notify = Arc::new(Notify::new());
        let discovery = NotifyingDiscovery {
            notify: notify.clone(),
        };
        let mut lb = LoadBalancer::<selection::RoundRobin>::from_backends(Backends::new(Box::new(
            discovery,
        )));
        lb.update_frequency = Some(Duration::from_secs(60));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // No sender remains, so shutdown can never be signaled. That must not
        // be read as "already shutting down": the service would return before
        // ever running discovery, and its dropped notifier would signal ready.
        drop(shutdown_tx);

        let handle = tokio::spawn(async move { lb.run(shutdown_rx, None).await });

        tokio::time::timeout(Duration::from_secs(1), notify.notified())
            .await
            .expect("discovery should still run with no shutdown sender left");
        handle.abort();
    }

    #[tokio::test]
    async fn run_continues_after_a_non_shutdown_watch_change() {
        let notify = Arc::new(Notify::new());
        let discovery = NotifyingDiscovery {
            notify: notify.clone(),
        };
        let mut lb = LoadBalancer::<selection::RoundRobin>::from_backends(Backends::new(Box::new(
            discovery,
        )));
        lb.update_frequency = Some(Duration::from_secs(60));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { lb.run(shutdown_rx, None).await });

        // Let the first update land so the loop is parked in the sleep race.
        notify.notified().await;
        shutdown_tx.send(false).unwrap();

        // Yield generously so a service that was going to return has run.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !handle.is_finished(),
            "a non-shutdown watch change stopped the service"
        );

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("a real shutdown should still stop the service")
            .expect("background service task should not panic");
    }

    #[tokio::test]
    async fn run_returns_when_shutdown_while_updating() {
        let notify = Arc::new(Notify::new());
        let discovery = PendingDiscovery {
            notify: notify.clone(),
        };
        let lb = LoadBalancer::<selection::RoundRobin>::from_backends(Backends::new(Box::new(
            discovery,
        )));

        assert_run_exits_on_shutdown(lb, notify).await;
    }

    #[tokio::test]
    async fn run_returns_when_shutdown_while_health_checking() {
        let notify = Arc::new(Notify::new());
        let drop_notify = Arc::new(Notify::new());
        let mut lb =
            LoadBalancer::<selection::RoundRobin>::try_from_iter(["127.0.0.1:80"]).unwrap();
        lb.set_health_check(Box::new(PendingHealthCheck {
            notify: notify.clone(),
            drop_notify: drop_notify.clone(),
        }));

        assert_run_exits_on_shutdown(lb, notify).await;
        tokio::time::timeout(Duration::from_secs(1), drop_notify.notified())
            .await
            .expect("pending health check should be cancelled");
    }

    #[tokio::test]
    async fn run_aborts_parallel_health_check_on_shutdown() {
        let notify = Arc::new(Notify::new());
        let drop_notify = Arc::new(Notify::new());
        let mut lb =
            LoadBalancer::<selection::RoundRobin>::try_from_iter(["127.0.0.1:80"]).unwrap();
        lb.parallel_health_check = true;
        lb.set_health_check(Box::new(PendingHealthCheck {
            notify: notify.clone(),
            drop_notify: drop_notify.clone(),
        }));

        assert_run_exits_on_shutdown(lb, notify).await;
        tokio::time::timeout(Duration::from_secs(1), drop_notify.notified())
            .await
            .expect("parallel health check task should be aborted");
    }

    async fn assert_group_run_exits_on_shutdown(
        group: LoadBalancerGroup<selection::RoundRobin>,
        notify: Arc<Notify>,
    ) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            group.run(shutdown_rx, None).await;
        });

        notify.notified().await;
        shutdown_tx.send(true).unwrap();

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("background service should observe shutdown promptly")
            .expect("background service task should not panic");
    }

    #[tokio::test]
    async fn group_run_returns_when_shutdown_while_updating() {
        let notify = Arc::new(Notify::new());
        let discovery = PendingDiscovery {
            notify: notify.clone(),
        };
        let group = LoadBalancerGroup::<selection::RoundRobin>::from_backends_with_configs(
            Backends::new(Box::new(discovery)),
            [None],
        );

        assert_group_run_exits_on_shutdown(group, notify).await;
    }

    #[tokio::test]
    async fn group_run_returns_when_shutdown_while_health_checking() {
        let notify = Arc::new(Notify::new());
        let drop_notify = Arc::new(Notify::new());
        let mut backends = Backends::new(Static::try_from_iter(["127.0.0.1:80"]).unwrap());
        backends.set_health_check(Box::new(PendingHealthCheck {
            notify: notify.clone(),
            drop_notify: drop_notify.clone(),
        }));
        let group = LoadBalancerGroup::<selection::RoundRobin>::from_backends_with_configs(
            backends,
            [None],
        );

        assert_group_run_exits_on_shutdown(group, notify).await;
        tokio::time::timeout(Duration::from_secs(1), drop_notify.notified())
            .await
            .expect("pending health check should be cancelled");
    }

    #[tokio::test]
    async fn health_check_service_run_returns_when_shutdown_while_health_checking() {
        let notify = Arc::new(Notify::new());
        let drop_notify = Arc::new(Notify::new());
        let registry = Arc::new(HealthRegistry::new());
        registry.set_health_check(Box::new(PendingHealthCheck {
            notify: notify.clone(),
            drop_notify: drop_notify.clone(),
        }));
        // The view must outlive the service so its targets stay registered.
        let view = Backends::new_with_health_registry(
            Static::try_from_iter(["127.0.0.1:80"]).unwrap(),
            Arc::clone(&registry),
        );
        view.update(|_| {}).await.unwrap();

        let service = HealthCheckService::new(registry);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { service.run(shutdown_rx, None).await });

        notify.notified().await;
        shutdown_tx.send(true).unwrap();

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("health check service should observe shutdown promptly")
            .expect("health check service task should not panic");
        tokio::time::timeout(Duration::from_secs(1), drop_notify.notified())
            .await
            .expect("pending health check should be cancelled");
    }
}
