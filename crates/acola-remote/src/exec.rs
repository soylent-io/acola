//! Requests as futures (union-async A1): a request runs on the caller's thread until it first
//! waits, then, once woken, on one of a few executor threads, which never wait for the client.

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use crate::fs::{Done, Errno};

type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

struct Task {
    fut: Mutex<Option<BoxFuture>>,
    queue: Sender<Arc<Task>>,
}

impl Task {
    /// Polls the task until it waits or ends; a wake during the poll queues it again. A panic
    /// ends the task: dropping it answers its request with `EIO`.
    fn poll(self: &Arc<Self>) {
        let mut slot = self.fut.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = slot.as_mut() {
            let waker = Waker::from(self.clone());
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                f.as_mut().poll(&mut Context::from_waker(&waker))
            }));
            if !matches!(r, Ok(Poll::Pending)) {
                *slot = None;
            }
        }
    }
}

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        let _ = self.queue.send(self.clone());
    }
}

/// Runs futures: the first poll on the spawning thread, later ones on the executor's threads.
#[derive(Clone)]
pub struct Exec {
    queue: Sender<Arc<Task>>,
}

impl Exec {
    /// An executor with `threads` threads named `name-N`; they end when every `Exec` and
    /// waiting task is gone.
    pub fn new(threads: usize, name: &str) -> std::io::Result<Exec> {
        let (queue, rx) = channel::<Arc<Task>>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..threads {
            let rx = rx.clone();
            std::thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || {
                    loop {
                        let task = rx.lock().unwrap().recv();
                        match task {
                            Ok(t) => t.poll(),
                            Err(_) => return,
                        }
                    }
                })?;
        }
        Ok(Exec { queue })
    }

    /// Runs `f` here until it first waits.
    pub fn spawn(&self, f: impl Future<Output = ()> + Send + 'static) {
        let t = Arc::new(Task {
            fut: Mutex::new(Some(Box::pin(f))),
            queue: self.queue.clone(),
        });
        t.poll();
    }
}

struct Slot<T> {
    value: Option<Result<T, Errno>>,
    waker: Option<Waker>,
}

/// An answer to come through a [`Done`].
pub struct Answer<T>(Arc<Mutex<Slot<T>>>);

/// The sending half: an answer dropped unsent is `EIO` (the session ends).
struct Reply<T>(Option<Arc<Mutex<Slot<T>>>>);

/// Stores `r` in `slot` and wakes its task.
fn put<T>(slot: &Mutex<Slot<T>>, r: Result<T, Errno>) {
    let waker = {
        let mut s = slot.lock().unwrap();
        s.value = Some(r);
        s.waker.take()
    };
    if let Some(w) = waker {
        w.wake();
    }
}

impl<T> Reply<T> {
    fn send(mut self, r: Result<T, Errno>) {
        if let Some(s) = self.0.take() {
            put(&s, r);
        }
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            put(&s, Err(libc::EIO));
        }
    }
}

/// Goes on on an executor thread: for work too long for the thread that spawned the task.
pub async fn hop() {
    let mut queued = false;
    std::future::poll_fn(|cx| {
        if queued {
            return Poll::Ready(());
        }
        queued = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// Calls `f` with a [`Done`] whose answer the returned future gives. The `Done` may run with
/// a lock of the caller held: it only stores the answer and wakes the task.
pub fn answer<T: Send + 'static>(f: impl FnOnce(Done<T>)) -> Answer<T> {
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
    }));
    let reply = Reply(Some(slot.clone()));
    f(Box::new(move |r| reply.send(r)));
    Answer(slot)
}

impl<T> Future for Answer<T> {
    type Output = Result<T, Errno>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut s = self.0.lock().unwrap();
        match s.value.take() {
            Some(v) => Poll::Ready(v),
            None => {
                s.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// Waits on the calling thread for `f`.
#[cfg(test)]
pub fn block_on<T>(f: impl Future<Output = T>) -> T {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return v;
        }
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;

    #[test]
    fn an_answer_at_once_ends_the_task_on_the_spawning_thread() {
        let e = Exec::new(1, "test-exec").unwrap();
        let (tx, rx) = sync_channel(1);
        let here = std::thread::current().id();
        e.spawn(async move {
            let v = answer(|d: Done<u32>| d(Ok(7))).await;
            tx.send((v, std::thread::current().id())).unwrap();
        });
        assert_eq!(rx.try_recv().unwrap(), (Ok(7), here));
    }

    #[test]
    fn an_answer_from_another_thread_goes_on_on_the_executor() {
        let e = Exec::new(2, "test-exec").unwrap();
        let (tx, rx) = sync_channel(1);
        let (dtx, drx) = sync_channel::<Done<u32>>(1);
        e.spawn(async move {
            let a = answer(|d| dtx.send(d).unwrap()).await;
            let b = answer(|d: Done<u32>| d(Ok(1))).await;
            tx.send((a, b, std::thread::current().name().map(String::from)))
                .unwrap();
        });
        assert!(rx.try_recv().is_err(), "waits");
        let d = drx.recv().unwrap();
        std::thread::spawn(move || d(Ok(5)));
        let (a, b, name) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((a, b), (Ok(5), Ok(1)));
        assert!(name.unwrap().starts_with("test-exec-"));
    }

    #[test]
    fn a_panicking_task_ends_and_drops_its_future() {
        struct Dropped(std::sync::mpsc::SyncSender<()>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let e = Exec::new(1, "test-exec").unwrap();
        let (tx, rx) = sync_channel(1);
        e.spawn(async move {
            let _d = Dropped(tx);
            panic!("test");
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_done_dropped_unanswered_is_eio() {
        assert_eq!(block_on(answer(|d: Done<u32>| drop(d))), Err(libc::EIO));
    }

    #[test]
    fn many_tasks_wait_without_threads() {
        let e = Exec::new(1, "test-exec").unwrap();
        let (tx, rx) = channel();
        let mut held = Vec::new();
        for i in 0..1000u32 {
            let (dtx, drx) = sync_channel::<Done<u32>>(1);
            let tx = tx.clone();
            e.spawn(async move {
                let v = answer(|d| dtx.send(d).unwrap()).await.unwrap();
                tx.send(v + i).unwrap();
            });
            held.push(drx.recv().unwrap());
        }
        for d in held {
            d(Ok(1));
        }
        let mut got: Vec<u32> = (0..1000)
            .map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        got.sort();
        assert_eq!(got, (1..=1000).collect::<Vec<_>>());
    }
}
