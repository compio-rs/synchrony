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
/// If a send races with dropping the [`Receiver`](sync::Receiver), it may
/// succeed and drop queued values on the sending thread, including values
/// from other senders. Avoid holding locks that their destructors may take.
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

    impl<T> Chan<T> {
        #[cold]
        fn drain(&self) {
            while self.queue.pop().is_some() {}
        }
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
            // wake and Receiver::drop's take both do an AcqRel RMW even
            // without a waker. Either the receiver sees this push or we
            // see the close. See atomic_waker_ordering and
            // https://github.com/rust-lang/futures-rs/blob/0.3.34/futures-core/src/task/__internal/atomic_waker.rs#L364-L388
            self.0.waker.wake();
            if self.0.closed.load(Ordering::Acquire) {
                self.0.drain();
            }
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
        pub async fn recv(&mut self) -> Option<T> {
            poll_fn(|cx| self.poll_recv(cx)).await
        }

        /// Polls for the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        ///
        /// Only the waker from the latest call is woken.
        pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
            if let Some(value) = self.0.queue.pop() {
                return Poll::Ready(Some(value));
            }
            self.0.waker.register(cx.waker());
            // The last sender's pushes must be visible to the final pop.
            let disconnected = self.0.senders.load(Ordering::Acquire) == 0;
            let value = self.0.queue.pop();
            if value.is_none() && !disconnected {
                return Poll::Pending;
            }
            drop(self.0.waker.take());
            Poll::Ready(value)
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            self.0.closed.store(true, Ordering::Release);
            drop(self.0.waker.take());
            self.0.drain();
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
        cell::{Cell, RefCell},
        collections::VecDeque,
        fmt,
        future::poll_fn,
        rc::Rc,
        task::{Context, Poll},
    };

    pub use super::SendError;
    use crate::unsync::waker_slot::WakerSlot;

    struct Chan<T> {
        queue: RefCell<VecDeque<T>>,
        waker: WakerSlot,
        senders: Cell<usize>,
        closed: Cell<bool>,
    }

    impl<T> Chan<T> {
        fn poll(&self) -> Poll<Option<T>> {
            match self.queue.borrow_mut().pop_front() {
                Some(value) => Poll::Ready(Some(value)),
                None if self.senders.get() == 0 => Poll::Ready(None),
                None => Poll::Pending,
            }
        }
    }

    /// Creates an unbounded channel.
    pub fn unbounded<T>() -> (Sender<T>, Receiver<T>) {
        let chan = Rc::new(Chan {
            queue: RefCell::new(VecDeque::new()),
            waker: WakerSlot::new(),
            senders: Cell::new(1),
            closed: Cell::new(false),
        });
        (Sender(chan.clone()), Receiver(chan))
    }

    /// The sending half of an unbounded channel. It can be cloned.
    pub struct Sender<T>(Rc<Chan<T>>);

    impl<T> Sender<T> {
        /// Sends a value, failing if the [`Receiver`] is dropped.
        pub fn send(&self, value: T) -> Result<(), SendError<T>> {
            if self.0.closed.get() {
                return Err(SendError(value));
            }
            self.0.queue.borrow_mut().push_back(value);
            self.0.waker.wake();
            Ok(())
        }
    }

    impl<T> Clone for Sender<T> {
        fn clone(&self) -> Self {
            self.0.senders.set(self.0.senders.get() + 1);
            Self(self.0.clone())
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            let remaining = self.0.senders.get() - 1;
            self.0.senders.set(remaining);
            if remaining == 0 {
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
    pub struct Receiver<T>(Rc<Chan<T>>);

    impl<T> Receiver<T> {
        /// Receives the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        pub async fn recv(&mut self) -> Option<T> {
            poll_fn(|cx| self.poll_recv(cx)).await
        }

        /// Polls for the next value, or `None` once every [`Sender`] is
        /// dropped and the channel is drained.
        ///
        /// Only the waker from the latest call is woken.
        pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
            if let Poll::Ready(res) = self.0.poll() {
                return Poll::Ready(res);
            }
            self.0.waker.register(cx.waker());
            // Waker callbacks can send a value or drop the last sender.
            let res = self.0.poll();
            if res.is_pending() {
                return Poll::Pending;
            }
            drop(self.0.waker.take());
            res
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            self.0.closed.set(true);
            drop(self.0.waker.take());
            drop(self.0.queue.take());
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

                let (tx, mut rx) = unbounded();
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
                let (tx, mut rx) = unbounded::<()>();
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

    // Exercise both directions of the empty-slot handshake under Miri.
    // Relaxed flags leave all synchronization to the actual AtomicWaker.
    #[test]
    fn atomic_waker_ordering() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        use futures_util::task::AtomicWaker;

        for i in 0..16 {
            let waker = AtomicWaker::new();
            let sent = AtomicBool::new(false);
            let closed = AtomicBool::new(false);
            let send = || {
                sent.store(true, Relaxed);
                waker.wake();
                closed.load(Relaxed)
            };
            let close = || {
                closed.store(true, Relaxed);
                drop(waker.take());
                sent.load(Relaxed)
            };

            thread::scope(|s| {
                if i % 2 == 0 {
                    let sender = s.spawn(send);
                    assert!(close() | sender.join().unwrap());
                } else {
                    let receiver = s.spawn(close);
                    assert!(send() | receiver.join().unwrap());
                }
            });
        }
    }

    #[test]
    fn sync_mpsc_threads() {
        const PER_THREAD: usize = 2_000;

        let (tx, mut rx) = crate::sync::mpsc::unbounded();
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
