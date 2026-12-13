//! A spinlock that MASKS INTERRUPTS for as long as it is held.
//!
//! Use it for any lock that can be taken both from code that runs with interrupts enabled and
//! from code that runs with them disabled (syscalls enter with IF=0, ISRs, the scheduler tick).
//! With a plain `spin::Mutex`, a holder running at IF=1 can be PREEMPTED mid-hold. If whatever
//! the core runs next takes the same lock at IF=0, it spins forever, and the holder, which can
//! only resume on that core, never gets to release it.
//!
//! That is not hypothetical. It is the M01 stall (2026-12-13): wait4's reap() locked every core's
//! scheduler inbox from its IF=1 polling loop, was preempted holding one, and the forking task
//! that ran next spun in `place_task` on the same inbox, freezing the core. The stall watchdog in
//! thermal.rs caught it as "inbox: HELD" on a core running nothing but its idle task.
//!
//! Rules for holders: never yield, sleep or block while holding the guard, and never take the same
//! lock again (spinlocks are not re-entrant). A holder that stalls for ~1 s is reported on serial
//! as `[IRQLOCK]` instead of hanging silently.

use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};

pub struct IrqMutex<T> {
    inner: spin::Mutex<T>,
}

pub struct IrqMutexGuard<'a, T> {
    guard: ManuallyDrop<spin::MutexGuard<'a, T>>,
    irq_was_on: bool,
}

impl<T> IrqMutex<T> {
    pub const fn new(value: T) -> Self {
        IrqMutex { inner: spin::Mutex::new(value) }
    }

    pub fn lock(&self) -> IrqMutexGuard<'_, T> {
        let irq_was_on = x86_64::instructions::interrupts::are_enabled();
        x86_64::instructions::interrupts::disable();
        let mut spins: u64 = 0;
        loop {
            if let Some(g) = self.inner.try_lock() {
                return IrqMutexGuard { guard: ManuallyDrop::new(g), irq_was_on };
            }
            spins += 1;
            if spins == 200_000_000 {
                crate::serial_println!("[IRQLOCK] stuck: an IRQ-masked lock has been held for ~1s (re-entry, or a holder that blocked?)");
            }
            core::hint::spin_loop();
        }
    }

    /// Non-blocking. On success interrupts stay masked until the guard drops; on failure the
    /// interrupt state is left exactly as it was.
    pub fn try_lock(&self) -> Option<IrqMutexGuard<'_, T>> {
        let irq_was_on = x86_64::instructions::interrupts::are_enabled();
        x86_64::instructions::interrupts::disable();
        match self.inner.try_lock() {
            Some(g) => Some(IrqMutexGuard { guard: ManuallyDrop::new(g), irq_was_on }),
            None => {
                if irq_was_on { x86_64::instructions::interrupts::enable(); }
                None
            }
        }
    }

    pub fn into_inner(self) -> T {
        self.inner.into_inner()
    }
}

impl<'a, T> Deref for IrqMutexGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T { &self.guard }
}

impl<'a, T> DerefMut for IrqMutexGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut T { &mut self.guard }
}

impl<'a, T> Drop for IrqMutexGuard<'a, T> {
    fn drop(&mut self) {
        // Release BEFORE re-enabling interrupts: a preemption between the two would reopen exactly
        // the window this type exists to close.
        unsafe { ManuallyDrop::drop(&mut self.guard); }
        if self.irq_was_on {
            x86_64::instructions::interrupts::enable();
        }
    }
}
