/// Multithreaded BiLock
pub mod sync {
    super::impl_bilock!(sync);

    unsafe impl<T: Send> Send for Inner<T> {}
    unsafe impl<T: Send> Sync for Inner<T> {}

    impl<T: Send> crate::AssertMt for BiLock<T> {}
    impl<T: Send> crate::AssertMt for BiLockAcquire<'_, T> {}
    impl<T: Send> crate::AssertMt for BiLockGuard<'_, T> {}
}

/// Singlethreaded BiLock
pub mod unsync {
    super::impl_bilock!(unsync);
}

macro_rules! impl_bilock {
    ($sync:ident) => {
        use std::{
            fmt::Debug,
            future::Future,
            ops::{Deref, DerefMut},
            pin::Pin,
            task::{Context, Poll},
        };

        crate::cfg_loom! {
            use std::cell::UnsafeCell;
        }

        use crate::$sync::{flag::Flag, shared::Shared, waker_slot::WakerSlot};

        /// A lock shared by two parties.
        pub struct BiLock<T>(Shared<Inner<T>>);

        impl<T> Debug for BiLock<T>
        where
            T: Debug,
        {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("BiLock")
                    .field("locked", &self.0.locked.get())
                    .finish()
            }
        }

        impl<T> BiLock<T> {
            /// Creates a new `BiLock` wrapping the supplied data, returning two
            /// handles to it.
            pub fn new(data: T) -> (Self, Self) {
                let inner = Shared::new(Inner {
                    data: UnsafeCell::new(data),
                    waiter: WakerSlot::new(),
                    locked: Flag::new(false),
                });
                (Self(inner.clone()), Self(inner))
            }

            /// Acquires the lock, returning a future that resolves to a guard
            pub fn lock(&self) -> BiLockAcquire<'_, T> {
                BiLockAcquire { inner: &self.0 }
            }

            /// Attempts to join two `BiLock`s into their original data.
            pub fn try_join(self, other: Self) -> Option<T> {
                if Shared::ptr_eq(&self.0, &other.0) {
                    drop(other);
                    let value = Shared::try_unwrap(self.0)
                        .map_err(|_| ())
                        .expect("BiLock is still shared")
                        .data
                        .into_inner();
                    Some(value)
                } else {
                    None
                }
            }

            /// Joins two `BiLock`s into their original data.
            #[allow(unused)]
            pub fn join(self, other: Self) -> T {
                if let Some(value) = self.try_join(other) {
                    value
                } else {
                    #[cold]
                    fn panic_unrelated() -> ! {
                        panic!("Unrelated `BiLock` passed to `BiLock::join`.")
                    }

                    panic_unrelated()
                }
            }
        }

        /// Future for acquiring a [`BiLock`]
        pub struct BiLockAcquire<'a, T> {
            inner: &'a Inner<T>,
        }

        impl<'a, T> Future for BiLockAcquire<'a, T> {
            type Output = BiLockGuard<'a, T>;

            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let inner = self.inner;
                if inner.locked.swap(true) {
                    inner.waiter.register(cx.waker());
                    // The other half may have unlocked before registration.
                    if inner.locked.swap(true) {
                        return Poll::Pending;
                    }
                }
                Poll::Ready(BiLockGuard { inner })
            }
        }

        struct Inner<T: ?Sized> {
            locked: Flag,
            waiter: WakerSlot,
            data: UnsafeCell<T>,
        }

        /// An RAII guard returned by a successful call to [`BiLock::lock`]
        pub struct BiLockGuard<'a, T: ?Sized> {
            inner: &'a Inner<T>,
        }

        impl<T: ?Sized> Deref for BiLockGuard<'_, T> {
            type Target = T;

            fn deref(&self) -> &Self::Target {
                unsafe { &*self.inner.data.get() }
            }
        }

        impl<T: ?Sized> DerefMut for BiLockGuard<'_, T> {
            fn deref_mut(&mut self) -> &mut Self::Target {
                unsafe { &mut *self.inner.data.get() }
            }
        }

        impl<T: ?Sized> Drop for BiLockGuard<'_, T> {
            fn drop(&mut self) {
                self.inner.locked.swap(false);
                self.inner.waiter.wake();
            }
        }
    };
}

use impl_bilock;

#[cfg(all(test, not(loom)))]
mod tests {
    use std::{
        pin::Pin,
        sync::{
            Arc, Barrier,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Wake, Waker},
        thread,
    };

    use super::sync::BiLock;

    struct Notified(AtomicBool);

    impl Wake for Notified {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn unlock_during_acquire() {
        let (a, b) = BiLock::new(());
        let guard = futures::executor::block_on(a.lock());
        let start = Barrier::new(2);
        let mut acquire = b.lock();
        let notified = Arc::new(Notified(AtomicBool::new(false)));
        let waker = Waker::from(notified.clone());
        let result = thread::scope(|s| {
            let waiter = s.spawn(|| {
                let mut cx = Context::from_waker(&waker);
                start.wait();
                Pin::new(&mut acquire).poll(&mut cx)
            });
            start.wait();
            drop(guard);
            waiter.join().unwrap()
        });
        assert!(result.is_ready() || notified.0.load(Ordering::Relaxed));
    }
}
