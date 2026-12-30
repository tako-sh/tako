use super::protocol::{WorkerRequest, decode_worker_response};
use super::{
    IMAGE_LOG_SOURCE, IMAGE_WORKER_EXECUTION_TIMEOUT, IMAGE_WORKER_IDLE_TIMEOUT,
    IMAGE_WORKER_MAX_CONCURRENCY, IMAGE_WORKER_MIN_CONCURRENCY, IMAGE_WORKER_QUEUE_CAPACITY,
};
use crate::{ImageError, TransformLimits, TransformOptions, TransformedImage};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tokio::sync::{Mutex, Semaphore, SemaphorePermit, TryAcquireError};
use tokio::time::timeout;

pub(super) async fn acquire_worker_slot() -> Result<SemaphorePermit<'static>, ImageError> {
    let slots = worker_slots();
    match slots.try_acquire() {
        Ok(permit) => return Ok(permit),
        Err(TryAcquireError::Closed) => return Err(ImageError::TransformFailed),
        Err(TryAcquireError::NoPermits) => {}
    }

    let _queue_slot = reserve_worker_queue_slot()?;
    slots
        .acquire()
        .await
        .map_err(|_| ImageError::TransformFailed)
}

/// Process ownership stays with the host runtime. Only the transport differs
/// between the deployed proxy and a local Docker or Podman client.
pub trait Worker: Sized + Send + 'static {
    fn spawn(app: &str) -> impl Future<Output = Result<Self, ImageError>> + Send;
    fn is_running(&mut self) -> bool;
    fn request(
        &mut self,
        app: &str,
        input: &[u8],
    ) -> impl Future<Output = Result<Vec<u8>, ImageError>> + Send;
    fn stop(self) -> impl Future<Output = ()> + Send;
}

pub struct Pool<W> {
    idle: Mutex<Vec<(Instant, W)>>,
    reaper: OnceLock<()>,
}

impl<W> Default for Pool<W> {
    fn default() -> Self {
        Self {
            idle: Mutex::default(),
            reaper: OnceLock::new(),
        }
    }
}

impl<W: Worker> Pool<W> {
    pub async fn transform(
        &'static self,
        app: &str,
        source: &[u8],
        content_type: Option<&str>,
        options: TransformOptions,
        limits: &TransformLimits,
    ) -> Result<TransformedImage, ImageError> {
        let _permit = acquire_worker_slot().await?;
        let request = WorkerRequest::new(source, content_type, options, limits);
        let input = serde_json::to_vec(&request).map_err(|_| ImageError::TransformFailed)?;
        let output = self.request(app, input).await?;
        decode_worker_response(&output, options.format)
    }

    async fn checkout(&self, app: &str) -> Result<W, ImageError> {
        loop {
            let next = self.idle.lock().await.pop();
            let Some((since, mut worker)) = next else {
                return W::spawn(app).await;
            };
            if since.elapsed() < IMAGE_WORKER_IDLE_TIMEOUT && worker.is_running() {
                return Ok(worker);
            }
            worker.stop().await;
        }
    }

    async fn request(&'static self, app_name: &str, input: Vec<u8>) -> Result<Vec<u8>, ImageError> {
        self.reaper.get_or_init(|| {
            tokio::spawn(async move {
                loop {
                    let next = self
                        .idle
                        .lock()
                        .await
                        .iter()
                        .map(|(since, _)| IMAGE_WORKER_IDLE_TIMEOUT.saturating_sub(since.elapsed()))
                        .min()
                        .unwrap_or(IMAGE_WORKER_IDLE_TIMEOUT);
                    tokio::time::sleep(next).await;
                    self.reap(Instant::now()).await;
                }
            });
        });
        let mut worker = self.checkout(app_name).await?;
        let result = timeout(
            IMAGE_WORKER_EXECUTION_TIMEOUT,
            worker.request(app_name, &input),
        )
        .await;
        match result {
            Ok(Ok(output)) => {
                self.idle.lock().await.push((Instant::now(), worker));
                Ok(output)
            }
            Ok(Err(error)) => {
                worker.stop().await;
                Err(error)
            }
            Err(_) => {
                tracing::warn!(app=%app_name, source=IMAGE_LOG_SOURCE, "Image worker request timed out");
                worker.stop().await;
                Err(ImageError::TransformFailed)
            }
        }
    }

    pub async fn reap(&self, now: Instant) {
        let mut workers = self.idle.lock().await;
        let mut expired = Vec::new();
        let mut index = 0;
        while index < workers.len() {
            if now.saturating_duration_since(workers[index].0) >= IMAGE_WORKER_IDLE_TIMEOUT {
                expired.push(workers.swap_remove(index).1);
            } else {
                index += 1;
            }
        }
        drop(workers);
        for worker in expired {
            worker.stop().await;
        }
    }
}

fn reserve_worker_queue_slot() -> Result<WorkerQueueSlot, ImageError> {
    let queue_depth = worker_queue_depth();
    let mut current = queue_depth.load(Ordering::Acquire);
    loop {
        if current >= IMAGE_WORKER_QUEUE_CAPACITY {
            return Err(ImageError::TransformQueueFull);
        }
        match queue_depth.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(WorkerQueueSlot),
            Err(next) => current = next,
        }
    }
}

struct WorkerQueueSlot;

impl Drop for WorkerQueueSlot {
    fn drop(&mut self) {
        worker_queue_depth().fetch_sub(1, Ordering::AcqRel);
    }
}

fn worker_slots() -> &'static Semaphore {
    static SLOTS: OnceLock<Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| Semaphore::new(worker_concurrency()))
}

fn worker_concurrency() -> usize {
    let parallelism = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(IMAGE_WORKER_MIN_CONCURRENCY);
    if parallelism <= 2 {
        IMAGE_WORKER_MIN_CONCURRENCY
    } else {
        (parallelism / 4).clamp(IMAGE_WORKER_MIN_CONCURRENCY, IMAGE_WORKER_MAX_CONCURRENCY)
    }
}

fn worker_queue_depth() -> &'static AtomicUsize {
    static DEPTH: OnceLock<AtomicUsize> = OnceLock::new();
    DEPTH.get_or_init(|| AtomicUsize::new(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn worker_concurrency_scales_with_host_without_exceeding_limit() {
        let concurrency = worker_concurrency();

        assert!(
            (IMAGE_WORKER_MIN_CONCURRENCY..=IMAGE_WORKER_MAX_CONCURRENCY).contains(&concurrency)
        );
    }

    #[tokio::test]
    async fn worker_slot_queue_waits_until_permit_is_available() {
        let _lock = acquire_worker_slot_test_lock().await;
        let permits = acquire_all_worker_slots().await;
        let mut queued = tokio::spawn(acquire_worker_slot());

        if timeout(Duration::from_millis(25), &mut queued)
            .await
            .is_ok()
        {
            panic!("queued worker slot returned early");
        }

        drop(permits);

        let _queued_permit = timeout(Duration::from_secs(1), queued)
            .await
            .expect("queued worker slot should acquire after release")
            .expect("queued worker task")
            .expect("queued worker slot");
    }

    #[tokio::test]
    async fn worker_slot_queue_rejects_when_capacity_is_reached() {
        let _lock = acquire_worker_slot_test_lock().await;
        assert_eq!(worker_queue_depth().load(Ordering::Acquire), 0);
        let permits = acquire_all_worker_slots().await;
        let mut queued = Vec::with_capacity(IMAGE_WORKER_QUEUE_CAPACITY);
        for _ in 0..IMAGE_WORKER_QUEUE_CAPACITY {
            queued.push(tokio::spawn(acquire_worker_slot()));
        }
        wait_for_worker_queue_depth(IMAGE_WORKER_QUEUE_CAPACITY).await;

        let result = acquire_worker_slot().await;

        assert!(matches!(result, Err(ImageError::TransformQueueFull)));
        drop(permits);
        for task in queued {
            let permit = timeout(Duration::from_secs(1), task)
                .await
                .expect("queued worker slot should acquire after release")
                .expect("queued worker task")
                .expect("queued worker slot");
            drop(permit);
        }
        assert_eq!(worker_queue_depth().load(Ordering::Acquire), 0);
    }

    async fn acquire_all_worker_slots() -> Vec<SemaphorePermit<'static>> {
        let mut permits = Vec::with_capacity(worker_concurrency());
        for _ in 0..worker_concurrency() {
            permits.push(acquire_worker_slot().await.expect("worker slot"));
        }
        permits
    }

    async fn acquire_worker_slot_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    async fn wait_for_worker_queue_depth(expected: usize) {
        for _ in 0..100 {
            if worker_queue_depth().load(Ordering::Acquire) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!(
            "worker queue depth did not reach {expected}; current={}",
            worker_queue_depth().load(Ordering::Acquire)
        );
    }
}
