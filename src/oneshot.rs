//! Oneshot channel.

use std::fmt;

/// Error returned by a `Receiver` when its `Sender` is dropped without
/// sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Canceled;

impl fmt::Display for Canceled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("oneshot canceled")
    }
}

impl std::error::Error for Canceled {}

/// Multithreaded oneshot channel
pub mod sync {
    use std::{
        fmt,
        future::Future,
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    pub use super::Canceled;
    use crate::sync::{mutex_blocking::Mutex, shared::Shared};

    struct State<T> {
        value: Option<T>,
        waker: Option<Waker>,
        sender: bool,
        receiver: bool,
    }

    impl<T> State<T> {
        fn poll(&mut self) -> Poll<Result<T, Canceled>> {
            match self.value.take() {
                Some(value) => Poll::Ready(Ok(value)),
                None if !self.sender => Poll::Ready(Err(Canceled)),
                None => Poll::Pending,
            }
        }
    }

    /// Creates a oneshot channel.
    pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let state = Shared::new(Mutex::new(State {
            value: None,
            waker: None,
            sender: true,
            receiver: true,
        }));
        (Sender(state.clone()), Receiver(state))
    }

    /// The sending half of a oneshot channel.
    pub struct Sender<T>(Shared<Mutex<State<T>>>);

    impl<T> Sender<T> {
        /// Sends a value, failing with it if the [`Receiver`] is dropped.
        pub fn send(self, value: T) -> Result<(), T> {
            let mut state = self.0.lock();
            if !state.receiver {
                return Err(value);
            }
            state.value = Some(value);
            Ok(())
        }

        /// Whether the [`Receiver`] is dropped.
        pub fn is_closed(&self) -> bool {
            !self.0.lock().receiver
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            let mut state = self.0.lock();
            state.sender = false;
            let waker = state.waker.take();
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

    /// The receiving half of a oneshot channel. It resolves to the sent
    /// value, or [`Canceled`] if the [`Sender`] is dropped without sending.
    pub struct Receiver<T>(Shared<Mutex<State<T>>>);

    impl<T> Future for Receiver<T> {
        type Output = Result<T, Canceled>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut state = self.0.lock();
            if let Poll::Ready(res) = state.poll() {
                return Poll::Ready(res);
            }
            if state
                .waker
                .as_ref()
                .is_some_and(|w| w.will_wake(cx.waker()))
            {
                return Poll::Pending;
            }

            // Dropping or cloning a waker may re-enter the channel.
            let old = state.waker.take();
            drop(state);
            drop(old);
            let waker = cx.waker().clone();

            // The sender may have finished while no waker was registered.
            let mut state = self.0.lock();
            if let Poll::Ready(res) = state.poll() {
                return Poll::Ready(res);
            }
            state.waker = Some(waker);
            Poll::Pending
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            let mut state = self.0.lock();
            state.receiver = false;
            let value = state.value.take();
            let waker = state.waker.take();
            drop(state);
            drop(value);
            drop(waker);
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

/// Singlethreaded oneshot channel
pub mod unsync {
    use std::{
        cell::Cell,
        fmt,
        future::Future,
        pin::Pin,
        rc::Rc,
        task::{Context, Poll},
    };

    pub use super::Canceled;
    use crate::unsync::waker_slot::WakerSlot;

    struct Chan<T> {
        value: Cell<Option<T>>,
        waker: WakerSlot,
        // Only the peer can observe the flag set by a departing half.
        closed: Cell<bool>,
    }

    /// Creates a oneshot channel.
    pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let chan = Rc::new(Chan {
            value: Cell::new(None),
            waker: WakerSlot::new(),
            closed: Cell::new(false),
        });
        (Sender(chan.clone()), Receiver(chan))
    }

    /// The sending half of a oneshot channel.
    pub struct Sender<T>(Rc<Chan<T>>);

    impl<T> Sender<T> {
        /// Sends a value, failing with it if the [`Receiver`] is dropped.
        pub fn send(self, value: T) -> Result<(), T> {
            if self.is_closed() {
                return Err(value);
            }
            self.0.value.set(Some(value));
            Ok(())
        }

        /// Whether the [`Receiver`] is dropped.
        pub fn is_closed(&self) -> bool {
            self.0.closed.get()
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            self.0.closed.set(true);
            self.0.waker.wake();
        }
    }

    impl<T> fmt::Debug for Sender<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Sender").finish_non_exhaustive()
        }
    }

    /// The receiving half of a oneshot channel. It resolves to the sent
    /// value, or [`Canceled`] if the [`Sender`] is dropped without sending.
    pub struct Receiver<T>(Rc<Chan<T>>);

    impl<T> Future for Receiver<T> {
        type Output = Result<T, Canceled>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if !self.0.closed.get() {
                self.0.waker.register(cx.waker());
                // Cloning the waker may close the channel before it is stored.
                if !self.0.closed.get() {
                    return Poll::Pending;
                }
                drop(self.0.waker.take());
            }
            Poll::Ready(self.0.value.take().ok_or(Canceled))
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            self.0.closed.set(true);
            drop(self.0.waker.take());
            drop(self.0.value.take());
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
        future::Future,
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll, Waker},
        thread,
    };

    use futures::task::{ArcWake, waker};

    use super::Canceled;

    struct Count(AtomicUsize);

    impl ArcWake for Count {
        fn wake_by_ref(this: &Arc<Self>) {
            this.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    macro_rules! test_oneshot {
        ($name:ident, $sync:ident) => {
            #[test]
            fn $name() {
                use crate::$sync::oneshot::channel;

                let count = Arc::new(Count(AtomicUsize::new(0)));
                let waker = waker(count.clone());
                let mut cx = Context::from_waker(&waker);
                let woken = || count.0.load(Ordering::Relaxed);

                // Sending wakes the waiting receiver once.
                let (tx, rx) = channel();
                let mut rx = pin!(rx);
                assert!(rx.as_mut().poll(&mut cx).is_pending());
                assert!(!tx.is_closed());
                tx.send(1).unwrap();
                assert_eq!(woken(), 1);
                assert_eq!(rx.poll(&mut cx), Poll::Ready(Ok(1)));

                // Dropping the sender wakes the receiver with `Canceled`.
                let (tx, rx) = channel::<i32>();
                let mut rx = pin!(rx);
                assert!(rx.as_mut().poll(&mut cx).is_pending());
                drop(tx);
                assert_eq!(woken(), 2);
                assert_eq!(rx.poll(&mut cx), Poll::Ready(Err(Canceled)));

                // Dropping the receiver closes the channel without leaking the
                // value.
                let (tx, rx) = channel();
                drop(rx);
                assert!(tx.is_closed());
                let value = Arc::new(());
                assert!(tx.send(value.clone()).is_err());
                assert_eq!(Arc::strong_count(&value), 1);

                let (tx, rx) = channel();
                tx.send(value.clone()).unwrap();
                drop(rx);
                assert_eq!(Arc::strong_count(&value), 1);
            }
        };
    }

    test_oneshot!(sync_oneshot, sync);
    test_oneshot!(unsync_oneshot, unsync);

    // A stored waker owning the only sender: replacing it resolves the
    // receiver, and dropping the receiver frees it.
    #[test]
    fn sync_oneshot_waker_owns_sender() {
        use crate::sync::oneshot::{Sender, channel};

        struct Owner(#[allow(dead_code)] Sender<u8>);

        impl ArcWake for Owner {
            fn wake_by_ref(_: &Arc<Self>) {}
        }

        let (tx, rx) = channel();
        let owner = Arc::new(Owner(tx));
        let weak = Arc::downgrade(&owner);
        let mut rx = pin!(rx);
        assert!(
            rx.as_mut()
                .poll(&mut Context::from_waker(&waker(owner)))
                .is_pending()
        );
        assert!(weak.upgrade().is_some());
        assert_eq!(
            rx.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(Canceled))
        );
        assert!(weak.upgrade().is_none());

        let (tx, rx) = channel();
        let owner = Arc::new(Owner(tx));
        let weak = Arc::downgrade(&owner);
        let mut rx = Box::pin(rx);
        assert!(
            rx.as_mut()
                .poll(&mut Context::from_waker(&waker(owner)))
                .is_pending()
        );
        drop(rx);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn sync_oneshot_threads() {
        let (tx, rx) = crate::sync::oneshot::channel();
        let handle = thread::spawn(move || tx.send(42).unwrap());
        assert_eq!(futures::executor::block_on(rx), Ok(42));
        handle.join().unwrap();
    }
}
