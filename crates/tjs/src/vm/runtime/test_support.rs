use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// The VM binding is process-global; serialize every test that enters it.
static VM_LOCK: Mutex<()> = Mutex::new(());

/// The process-wide VM test lock.
pub(crate) fn vm_lock() -> MutexGuard<'static, ()> {
    static HOST: OnceLock<()> = OnceLock::new();
    HOST.get_or_init(|| {
        tjs_stream::install(Arc::new(tjs_stream::FileStreams::local("")));
    });
    match VM_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

use crate::vm::runtime::stream as tjs_stream;
