use crate::Result;
use std::sync::Mutex;
use tokio::sync::Notify;

pub(crate) struct Completion<T> {
    result: Mutex<Option<Result<T>>>,
    completed: Notify,
}

impl<T> Completion<T>
where
    T: Clone,
{
    pub(crate) fn new() -> Self {
        Self { result: Mutex::new(None), completed: Notify::new() }
    }

    pub(crate) fn complete(&self, result: Result<T>) {
        *self.result.lock().unwrap() = Some(result);
        self.completed.notify_waiters();
    }

    pub(crate) async fn wait(&self) -> Result<T> {
        loop {
            let completed = self.completed.notified();
            if let Some(result) = self.result.lock().unwrap().clone() {
                return result;
            }
            completed.await;
        }
    }
}
