//! The tasks of a link's earlier connections, kept until they have
//! finished.
//!
//! A link runs its connection on spawned tasks. When the connection
//! ends, those tasks are asked to stop, but a task stops only at its
//! next await: until then it can still run, and still write the link's
//! shared flags. So a link keeps every task it has asked to stop, and
//! its next connect waits for all of them before the new connection
//! exists. Both link clients follow this one rule through
//! [`RetiredTasks`].

use tokio::task::JoinHandle;

/// Tasks asked to stop and not yet seen to finish: those a disconnect
/// aborted, and those a connect aborted but did not finish waiting for.
#[derive(Default)]
pub struct RetiredTasks(Vec<JoinHandle<()>>);

impl RetiredTasks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask a task to stop and keep it until [`finish`](Self::finish)
    /// has seen it end.
    pub fn retire(&mut self, task: JoinHandle<()>) {
        task.abort();
        self.0.push(task);
    }

    /// Keep a task without asking it to stop yet; `finish` asks.
    pub fn push(&mut self, task: JoinHandle<()>) {
        self.0.push(task);
    }

    /// Keep each of the tasks given; `finish` asks them to stop.
    pub fn extend(&mut self, tasks: impl IntoIterator<Item = JoinHandle<()>>) {
        self.0.extend(tasks);
    }

    /// Ask every kept task to stop, then wait for each to finish. All
    /// are asked before the first wait, and each stays kept until it
    /// has finished, so a caller dropped while it waits loses none: the
    /// rest are still here for the next call. A task stopped by the
    /// abort resolves with a cancellation error, the expected outcome.
    pub async fn finish(&mut self) {
        for task in &self.0 {
            task.abort();
        }
        while let Some(task) = self.0.last_mut() {
            let _ = task.await;
            self.0.pop();
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Waker};

    /// @test `retire` asks its task to stop at once; `finish` asks the
    /// tasks that were only kept, waits for every one and leaves none.
    #[tokio::test]
    async fn finish_stops_every_task_and_keeps_none() {
        let mut retired = RetiredTasks::new();
        let asked = tokio::spawn(std::future::pending::<()>());
        let asked_task = asked.abort_handle();
        retired.retire(asked);
        let kept = tokio::spawn(std::future::pending::<()>());
        let kept_task = kept.abort_handle();
        retired.push(kept);
        let extended = tokio::spawn(std::future::pending::<()>());
        let extended_task = extended.abort_handle();
        retired.extend(Some(extended));
        assert_eq!(retired.len(), 3);
        tokio::task::yield_now().await;
        assert!(
            asked_task.is_finished(),
            "retire did not ask its task to stop"
        );
        assert!(!kept_task.is_finished() && !extended_task.is_finished());

        retired.finish().await;
        assert!(retired.is_empty());
        assert!(kept_task.is_finished() && extended_task.is_finished());
    }

    /// @test A `finish` dropped while it waits keeps the tasks it has
    /// not seen end, already asked to stop, and the next `finish` waits
    /// for them. The task here blocks its worker where an abort cannot
    /// reach it until released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_finish_leaves_its_tasks_for_the_next() {
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (in_task, out_task) = (entered.clone(), release.clone());
        let mut retired = RetiredTasks::new();
        let blocking = tokio::spawn(async move {
            in_task.wait();
            out_task.wait();
            tokio::task::yield_now().await;
        });
        let blocking_task = blocking.abort_handle();
        retired.push(blocking);
        entered.wait();

        {
            let mut waiting = pin!(retired.finish());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(retired.len(), 1, "the dropped finish lost its task");
        assert!(!blocking_task.is_finished());

        release.wait();
        retired.finish().await;
        assert!(retired.is_empty());
        assert!(blocking_task.is_finished());
    }
}
