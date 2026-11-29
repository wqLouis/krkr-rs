use std::sync::{Mutex, MutexGuard};

/// The VM binding is process-global; serialize every test that enters it.
static VM_LOCK: Mutex<()> = Mutex::new(());

/// The process-wide VM test lock.
pub(crate) fn vm_lock() -> MutexGuard<'static, ()> {
    match VM_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
