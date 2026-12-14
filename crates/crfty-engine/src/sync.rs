//! The workspace's single mutex poisoning policy.
//!
//! A poisoned mutex only records that some holder panicked; the panic itself
//! is reported where its thread is joined or caught. Refusing the lock
//! afterwards would turn one panic into a permanent outage of the owning
//! subsystem, such as a worker registry that rejects every later request,
//! while conversions may still be running for hours. Critical sections
//! therefore keep their guarded value valid at every point that can panic.
//! Acquisition clears the flag, releases the poisoned guard, logs once with
//! its call site and acquires again. Logging only after the release lets the
//! log sink's own mutex report its poisoning through itself.

use std::{
    panic::Location,
    sync::{Condvar, Mutex, MutexGuard, PoisonError, TryLockError},
};

#[track_caller]
pub fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    lock_at(mutex, Location::caller())
}

fn lock_at<'a, T: ?Sized>(mutex: &'a Mutex<T>, caller: &Location<'_>) -> MutexGuard<'a, T> {
    loop {
        match mutex.lock() {
            Ok(guard) => return guard,
            Err(poisoned) => recover(mutex, poisoned, caller),
        }
    }
}

/// `None` means another holder has the lock; poisoning never does.
#[track_caller]
pub fn try_lock<T: ?Sized>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    let caller = Location::caller();
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(poisoned)) => recover(mutex, poisoned, caller),
        }
    }
}

/// `guard` must come from `mutex`. Recovery reacquires the lock, so the
/// caller sees it as a spurious wakeup and rechecks its condition.
#[track_caller]
pub(crate) fn wait<'a, T>(
    condvar: &Condvar,
    mutex: &'a Mutex<T>,
    guard: MutexGuard<'a, T>,
) -> MutexGuard<'a, T> {
    let caller = Location::caller();
    match condvar.wait(guard) {
        Ok(guard) => guard,
        Err(poisoned) => {
            recover(mutex, poisoned, caller);
            lock_at(mutex, caller)
        }
    }
}

fn recover<T: ?Sized, G>(mutex: &Mutex<T>, poisoned: PoisonError<G>, caller: &Location<'_>) {
    mutex.clear_poison();
    drop(poisoned);
    tracing::warn!(
        %caller,
        guarded = std::any::type_name::<T>(),
        "Recovered a mutex poisoned by a panicking holder"
    );
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Condvar, Mutex},
        thread,
    };

    use super::{lock, try_lock, wait};

    fn poison(mutex: &Arc<Mutex<u32>>) {
        let holder = Arc::clone(mutex);
        let joined = thread::spawn(move || {
            let mut value = lock(&holder);
            *value = 7;
            panic!("injected panic while holding the guard");
        })
        .join();
        assert!(joined.is_err());
        assert!(mutex.is_poisoned());
    }

    #[test]
    fn lock_recovers_the_value_and_clears_the_poison() {
        let mutex = Arc::new(Mutex::new(0));
        poison(&mutex);
        assert_eq!(*lock(&mutex), 7);
        assert!(!mutex.is_poisoned());
    }

    #[test]
    fn try_lock_recovers_poison_but_reports_contention() {
        let mutex = Arc::new(Mutex::new(0));
        poison(&mutex);
        let guard = try_lock(&mutex);
        assert_eq!(guard.as_deref(), Some(&7));
        assert!(!mutex.is_poisoned());
        assert!(try_lock(&mutex).is_none());
    }

    #[test]
    fn wait_recovers_a_mutex_poisoned_while_waiting() {
        let shared = Arc::new((Mutex::new(0_u32), Condvar::new()));
        let waiter = Arc::clone(&shared);
        let woken = thread::spawn(move || {
            let (mutex, condvar) = &*waiter;
            let mut value = lock(mutex);
            *value = 1;
            while *value == 1 {
                value = wait(condvar, mutex, value);
            }
            *value
        });
        let poisoner = Arc::clone(&shared);
        let poisoned = thread::spawn(move || {
            let (mutex, condvar) = &*poisoner;
            loop {
                let mut value = lock(mutex);
                if *value == 1 {
                    *value = 2;
                    condvar.notify_all();
                    panic!("injected panic while the waiter sleeps");
                }
                drop(value);
                thread::yield_now();
            }
        })
        .join();
        assert!(poisoned.is_err());
        assert_eq!(woken.join().ok(), Some(2));
        assert!(!shared.0.is_poisoned());
    }
}
