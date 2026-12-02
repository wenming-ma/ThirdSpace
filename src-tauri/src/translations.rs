use std::future::Future;
use std::sync::Mutex;
use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct Translations {
    active: Mutex<Active>,
}

#[derive(Default)]
struct Active {
    id: u64,
    cancel: Option<oneshot::Sender<()>>,
}

pub(crate) struct Request {
    pub id: u64,
    cancelled: oneshot::Receiver<()>,
}

impl Translations {
    pub fn start(&self) -> Request {
        let (cancel, cancelled) = oneshot::channel();
        let mut active = self.active.lock().unwrap();
        active.id += 1;
        // Dropping the previous sender wakes its request, including during retry backoff.
        active.cancel = Some(cancel);
        Request {
            id: active.id,
            cancelled,
        }
    }

    pub fn is_current(&self, id: u64) -> bool {
        self.active.lock().unwrap().id == id
    }

    pub fn commit<T>(&self, id: u64, write: impl FnOnce() -> T) -> Option<T> {
        // Registering a new request and writing the previous result must be ordered.
        let active = self.active.lock().unwrap();
        (active.id == id).then(write)
    }
}

impl Request {
    pub async fn until_superseded<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = &mut self.cancelled => None,
            result = work => Some(result),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_trigger_drops_work_in_progress_and_skips_superseded_triggers() {
        let requests = Translations::default();
        let mut first = requests.start();
        let (started, running) = oneshot::channel();
        let (response, delayed_response) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            first
                .until_superseded(async {
                    started.send(()).unwrap();
                    delayed_response.await.unwrap();
                })
                .await
        });
        running.await.unwrap();
        let mut second = requests.start();
        let mut last = requests.start();
        assert!(task.await.unwrap().is_none());
        assert!(response.send(()).is_err());
        assert!(second
            .until_superseded(async { panic!("obsolete request was sent") })
            .await
            .is_none());
        assert_eq!(
            last.until_superseded(async { "latest" }).await,
            Some("latest")
        );
    }

    #[tokio::test]
    async fn late_clipboard_write_is_discarded_even_after_response_arrives() {
        let requests = Translations::default();
        let mut old = requests.start();
        let old_result = old.until_superseded(async { "old" }).await.unwrap();
        let latest = requests.start();
        let mut clipboard = "new input";
        assert!(requests.commit(old.id, || clipboard = old_result).is_none());
        assert_eq!(clipboard, "new input");
        assert!(requests
            .commit(latest.id, || clipboard = "new translation")
            .is_some());
        assert_eq!(clipboard, "new translation");
    }

    #[tokio::test]
    async fn latest_failure_does_not_restore_an_older_translation() {
        let requests = Translations::default();
        let mut first = requests.start();
        let ready_to_write = first
            .until_superseded(async { "old translation" })
            .await
            .unwrap();
        let mut last = requests.start();
        let failure = last
            .until_superseded(async { Err::<(), _>("offline") })
            .await;
        assert_eq!(failure, Some(Err("offline")));
        let mut clipboard = "latest input";
        assert!(requests
            .commit(first.id, || clipboard = ready_to_write)
            .is_none());
        assert_eq!(clipboard, "latest input");
    }
}
