//! Unbounded multi-producer, single-consumer channel.
//!
//! `sync` version is built on [`crossbeam_queue::SegQueue`] and
//! [`futures_util::task::AtomicWaker`]; unsync version is a hand-rolled
//! singlethreaded queue with the same API.

use std::fmt;

/// Error returned by `Sender::send` when the `Receiver` is dropped, carrying
/// back the value.
pub struct SendError<T>(pub T);

impl<T> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SendError(..)")
    }
}

impl<T> fmt::Display for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sending on a closed channel")
    }
}

impl<T> std::error::Error for SendError<T> {}

/// Multithreaded unbounded channel
///
/// A value sent while the [`Receiver`](sync::Receiver) is being dropped may be
/// accepted, and is then dropped with the channel once every
/// [`Sender`](sync::Sender) is gone.
pub mod sync {
    use std::{
        fmt,
        future::poll_fn,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        task::{Context, Poll},
    };

    use crossbeam_queue::SegQueue;
    use futures_util::task::AtomicWaker;

    pub use super::SendError;

    struct Chan<T> {
        queue: SegQueue<T>,
        waker: AtomicWaker,
        senders: AtomicUsize,
        closed: AtomicBool,
    }

    /// Creates an unbounded channel.
    pub fn unbounded<T>() -> (Sender<T>, Receiver<T>) {
        let chan = Arc::new(Chan {
            queue: SegQueue::new(),
            waker: AtomicWaker::new(),
            senders: AtomicUsize::new(1),
            closed: AtomicBool::new(false),
        });
        (Sender(chan.clone()), Receiver(chan))
    }

    /// The sending half of an unbounded channel. It can be cloned.
    pub struct Sender<T>(Arc<Chan<T>>);

    impl<T> Sender<T> {
        /// Sends a value, failing if the [`Receiver`] is dropped.
        pub fn send(&self, value: T) -> Result<(), SendError<T>> {
            if self.0.closed.load(Ordering::Acquire) {
                return Err(SendError(value));
            }
            self.0.queue.push(value);
            self.0.waker.wake();
            Ok(())
        }
    }

    impl<T> Clone for Sender<T> {
        fn clone(&self) -> Self {
            self.0.senders.fetch_add(1, Ordering::Relaxed);
            Self(self.0.clone())
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            if self.0.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.0.waker.wake();
            }
        }
    }

    impl<T> fmt::Debug for Sender<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Sender").finish_non_exhaustive()
        }
    }

    /// The receiving half of an unbounded channel.
    pub struct Receiver<T>(Arc<Chan<T>>);

    impl<T> Receiver<T> {
        /// Receives the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        pub async fn recv(&self) -> Option<T> {
            poll_fn(|cx| self.poll_recv(cx)).await
        }

        /// Polls for the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        ///
        /// Only the waker from the latest call is woken.
        pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<T>> {
            if let Some(value) = self.0.queue.pop() {
                return Poll::Ready(Some(value));
            }
            self.0.waker.register(cx.waker());
            // Pop again so a push racing the registration is not missed.
            if let Some(value) = self.0.queue.pop() {
                return Poll::Ready(Some(value));
            }
            if self.0.senders.load(Ordering::Acquire) == 0 {
                // The last sender's pushes happen before its count drop.
                return Poll::Ready(self.0.queue.pop());
            }
            Poll::Pending
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            self.0.closed.store(true, Ordering::Release);
            drop(self.0.waker.take());
            while self.0.queue.pop().is_some() {}
        }
    }

    impl<T> fmt::Debug for Receiver<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Receiver").finish_non_exhaustive()
        }
    }

    impl<T: Send> crate::AssertMt for Sender<T> {}
    impl<T: Send> crate::AssertMt for Receiver<T> {}
}

/// Singlethreaded unbounded channel
pub mod unsync {
    use std::{
        cell::RefCell,
        collections::VecDeque,
        fmt,
        future::poll_fn,
        rc::Rc,
        task::{Context, Poll, Waker},
    };

    pub use super::SendError;

    struct State<T> {
        queue: VecDeque<T>,
        waker: Option<Waker>,
        senders: usize,
        closed: bool,
    }

    impl<T> State<T> {
        fn poll(&mut self) -> Poll<Option<T>> {
            match self.queue.pop_front() {
                Some(value) => Poll::Ready(Some(value)),
                None if self.senders == 0 => Poll::Ready(None),
                None => Poll::Pending,
            }
        }
    }

    /// Creates an unbounded channel.
    pub fn unbounded<T>() -> (Sender<T>, Receiver<T>) {
        let state = Rc::new(RefCell::new(State {
            queue: VecDeque::new(),
            waker: None,
            senders: 1,
            closed: false,
        }));
        (Sender(state.clone()), Receiver(state))
    }

    /// The sending half of an unbounded channel. It can be cloned.
    pub struct Sender<T>(Rc<RefCell<State<T>>>);

    impl<T> Sender<T> {
        /// Sends a value, failing if the [`Receiver`] is dropped.
        pub fn send(&self, value: T) -> Result<(), SendError<T>> {
            let mut state = self.0.borrow_mut();
            if state.closed {
                return Err(SendError(value));
            }
            state.queue.push_back(value);
            let waker = state.waker.take();
            drop(state);
            if let Some(waker) = waker {
                waker.wake();
            }
            Ok(())
        }
    }

    impl<T> Clone for Sender<T> {
        fn clone(&self) -> Self {
            self.0.borrow_mut().senders += 1;
            Self(self.0.clone())
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            let mut state = self.0.borrow_mut();
            state.senders -= 1;
            let waker = if state.senders == 0 {
                state.waker.take()
            } else {
                None
            };
            drop(state);
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    impl<T> fmt::Debug for Sender<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Sender").finish_non_exhaustive()
        }
    }

    /// The receiving half of an unbounded channel.
    pub struct Receiver<T>(Rc<RefCell<State<T>>>);

    impl<T> Receiver<T> {
        /// Receives the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        pub async fn recv(&self) -> Option<T> {
            poll_fn(|cx| self.poll_recv(cx)).await
        }

        /// Polls for the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        ///
        /// Only the waker from the latest call is woken.
        pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<T>> {
            let mut state = self.0.borrow_mut();
            if let Poll::Ready(res) = state.poll() {
                return Poll::Ready(res);
            }
            let old = match &state.waker {
                Some(waker) if waker.will_wake(cx.waker()) => None,
                _ => state.waker.replace(cx.waker().clone()),
            };
            drop(state);
            match old {
                // The old waker is dropped after the borrow, as it may own a
                // sender; check again without registering.
                Some(old) => {
                    drop(old);
                    self.0.borrow_mut().poll()
                }
                None => Poll::Pending,
            }
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            let mut state = self.0.borrow_mut();
            state.closed = true;
            let waker = state.waker.take();
            let queue = std::mem::take(&mut state.queue);
            drop(state);
            drop(waker);
            drop(queue);
        }
    }

    impl<T> fmt::Debug for Receiver<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Receiver").finish_non_exhaustive()
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
        thread,
    };

    use futures::task::{ArcWake, waker};

    struct Count(AtomicUsize);

    impl ArcWake for Count {
        fn wake_by_ref(this: &Arc<Self>) {
            this.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    macro_rules! test_mpsc {
        ($name:ident, $sync:ident) => {
            #[test]
            fn $name() {
                use crate::$sync::mpsc::unbounded;

                let count = Arc::new(Count(AtomicUsize::new(0)));
                let waker = waker(count.clone());
                let mut cx = Context::from_waker(&waker);
                let woken = || count.0.load(Ordering::Relaxed);

                let (tx, rx) = unbounded();
                let tx2 = tx.clone();
                assert!(rx.poll_recv(&mut cx).is_pending());
                tx.send(1).unwrap();
                tx2.send(2).unwrap();
                assert!(woken() >= 1);
                assert_eq!(rx.poll_recv(&mut cx), Poll::Ready(Some(1)));
                assert_eq!(rx.poll_recv(&mut cx), Poll::Ready(Some(2)));

                // Only the last sender's drop wakes, and then the stream ends.
                assert!(rx.poll_recv(&mut cx).is_pending());
                let before = woken();
                drop(tx);
                assert_eq!(woken(), before);
                drop(tx2);
                assert_eq!(woken(), before + 1);
                assert_eq!(rx.poll_recv(&mut cx), Poll::Ready(None));

                // Dropping the receiver forgets its waker.
                let (tx, rx) = unbounded::<()>();
                assert!(rx.poll_recv(&mut cx).is_pending());
                let before = woken();
                drop(rx);
                drop(tx);
                assert_eq!(woken(), before);

                // Dropping the receiver frees queued values and fails later sends.
                let (tx, rx) = unbounded();
                let value = Arc::new(());
                tx.send(value.clone()).unwrap();
                drop(rx);
                assert_eq!(Arc::strong_count(&value), 1);
                assert!(tx.send(value.clone()).is_err());
                assert_eq!(Arc::strong_count(&value), 1);
            }
        };
    }

    test_mpsc!(sync_mpsc, sync);
    test_mpsc!(unsync_mpsc, unsync);

    #[test]
    fn sync_mpsc_threads() {
        const PER_THREAD: usize = 2_000;

        let (tx, rx) = crate::sync::mpsc::unbounded();
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let tx = tx.clone();
                thread::spawn(move || {
                    for i in 0..PER_THREAD {
                        tx.send((t, i)).unwrap();
                    }
                })
            })
            .collect();
        drop(tx);

        let mut next = [0; 4];
        futures::executor::block_on(async {
            while let Some((t, i)) = rx.recv().await {
                assert_eq!(next[t], i);
                next[t] += 1;
            }
        });
        assert_eq!(next, [PER_THREAD; 4]);
        handles.into_iter().for_each(|h| h.join().unwrap());
    }
}
