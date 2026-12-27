//! Defer VM activity notifications until the initiating thread drops its
//! device guards. Keep callbacks synchronous with the exit and its VM lease.
//! Do not queue references into the device or transfer opaque contexts to
//! another thread. Unlocked callers retain immediate delivery.
pub(crate) enum Notification {
    Disk(fn(*mut (), u8), *mut (), u8),
    Net(fn(*mut ()), *mut ()),
    #[cfg(feature = "linux")]
    Input(fn(usize, u32), usize, u32),
}

impl Notification {
    fn deliver(self) {
        match self {
            Self::Disk(f, ctx, port) => f(ctx, port),
            Self::Net(f, ctx) => f(ctx),
            #[cfg(feature = "linux")]
            Self::Input(f, slot, irq) => f(slot, irq),
        }
    }

    pub(crate) fn send(self) {
        #[cfg(feature = "std")]
        let action = PENDING.with(|cell| {
            if let Some(queue) = cell.borrow_mut().as_mut() {
                queue.push(self);
                None
            } else {
                Some(self)
            }
        });
        #[cfg(not(feature = "std"))]
        let action = Some(self);
        if let Some(action) = action {
            action.deliver();
        }
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static PENDING: core::cell::RefCell<Option<alloc::vec::Vec<Notification>>> =
        const { core::cell::RefCell::new(None) };
}

/// Create before taking a lock and drop after releasing it. Only the outer
/// scope drains notifications. Detach first so callbacks can re-enter.
pub(crate) struct Batch(bool);

impl Batch {
    pub(crate) fn begin() -> Self {
        #[cfg(feature = "std")]
        return Self(PENDING.with(|cell| {
            let mut queue = cell.borrow_mut();
            if queue.is_some() {
                return false;
            }
            *queue = Some(alloc::vec::Vec::new());
            true
        }));
        #[cfg(not(feature = "std"))]
        Self(false)
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        #[cfg(feature = "std")]
        if self.0 {
            let queue = PENDING.with(|cell| cell.take().unwrap());
            if !std::thread::panicking() {
                for action in queue {
                    action.deliver();
                }
            }
        }
    }
}
