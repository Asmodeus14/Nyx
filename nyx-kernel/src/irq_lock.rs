//! M2-T4: a spin lock that masks interrupts on THIS core for as long as it is held.
//!
//! ★ Why. A bare spin lock that is taken both from code that can be interrupted and from code an
//! interrupt can run (an ISR, the scheduler tick, the page-fault handler) can deadlock a core
//! against ITSELF: the holder is interrupted, the handler asks for the same lock, and spins forever
//! on a lock that only the code it interrupted can release. Nothing is printed; the core just stops.
//! `MEMORY_MANAGER` was such a lock (taken by kernel tasks with IF=1, by syscalls, by the
//! page-fault handler, by drivers' `virt_to_phys` and by the scheduler's reclamation).
//!
//! Masking on acquire closes the interrupt half of that: while this core holds the lock, nothing
//! maskable can run on it. It does NOT cover:
//!   - a page FAULT while held (an exception, not maskable): holders must not touch memory that can
//!     fault, which is why every `MEMORY_MANAGER` holder reaches frames through the physical-memory
//!     map, never a user address;
//!   - NMIs, which the TLB shootdown uses on purpose: a core spinning here with IF=0 still acks a
//!     shootdown, so a waiter can never stall one.
//!
//! The kernel heap already does the same (`allocator::IrqSafeHeap`), and `serial::_print` too.
//!
//! Restores the interrupt flag to what it was before `lock`, so it nests correctly inside a syscall
//! (IF already 0) or an interrupt handler.

use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use x86_64::instructions::interrupts;

pub struct IrqMutex<T> {
    inner: spin::Mutex<T>,
}

pub struct IrqGuard<'a, T> {
    guard: ManuallyDrop<spin::MutexGuard<'a, T>>,
    were_enabled: bool,
}

impl<T> IrqMutex<T> {
    pub const fn new(value: T) -> Self { IrqMutex { inner: spin::Mutex::new(value) } }

    /// Mask interrupts on this core, then spin for the lock.
    pub fn lock(&self) -> IrqGuard<'_, T> {
        let were_enabled = interrupts::are_enabled();
        interrupts::disable();
        IrqGuard { guard: ManuallyDrop::new(self.inner.lock()), were_enabled }
    }

    /// One attempt. Interrupts are left exactly as they were if it fails.
    pub fn try_lock(&self) -> Option<IrqGuard<'_, T>> {
        let were_enabled = interrupts::are_enabled();
        interrupts::disable();
        match self.inner.try_lock() {
            Some(g) => Some(IrqGuard { guard: ManuallyDrop::new(g), were_enabled }),
            None => {
                if were_enabled { interrupts::enable(); }
                None
            }
        }
    }
}

impl<'a, T> Drop for IrqGuard<'a, T> {
    fn drop(&mut self) {
        // Release the lock FIRST, then restore IF: an interrupt taken in between must not find
        // this core still holding it.
        unsafe { ManuallyDrop::drop(&mut self.guard); }
        if self.were_enabled { interrupts::enable(); }
    }
}

impl<'a, T> Deref for IrqGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T { &self.guard }
}

impl<'a, T> DerefMut for IrqGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut T { &mut self.guard }
}
