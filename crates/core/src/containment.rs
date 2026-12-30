use anyhow::{Result, anyhow};
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use tracing::error;

pub(crate) fn contain_panic<T>(step: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        let cause = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown cause".to_string());
        Err(anyhow!("panic in {step}: {cause}"))
    })
}

/// FFmpeg reads through a C callback, where an unwinding panic aborts the process
pub(crate) struct ContainedReader<R> {
    inner: R,
    failed: bool,
}

impl<R: Read> ContainedReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            failed: false,
        }
    }
}

impl<R: Read> Read for ContainedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.failed {
            return Ok(0);
        }
        match contain_panic("ingress reader", || Ok(self.inner.read(buf))) {
            Ok(read) => read,
            Err(e) => {
                error!("Ending stream: {e}");
                self.failed = true;
                Ok(0)
            }
        }
    }
}
