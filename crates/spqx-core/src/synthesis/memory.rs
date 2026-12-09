//! Process-local MLX allocator limits, not whole-device or cross-process reservations.
use super::Backend;
use anyhow::{bail, Result};
/// Owned process-local allocator policy. Do not change it concurrently with other model owners.
pub struct MemoryLimit {
    #[cfg(spqx_mlx)]
    previous: Option<(usize, usize)>,
}
impl MemoryLimit {
    /// Apply an explicit MLX allocation/cache bound before loading weights.
    /// Engines without a qualified allocator limit reject it rather than ignore it.
    pub fn apply(backend: Backend, bytes: Option<usize>) -> Result<Self> {
        if let Some(bytes) = bytes {
            if bytes == 0 {
                bail!("memory limit must be positive");
            }
            #[cfg(spqx_mlx)]
            if backend == Backend::Mlx {
                use crate::backend::mlx::ffi;
                let (mut limit, mut cache) = (0, 0);
                if unsafe { ffi::mlx_set_memory_limit(&mut limit, bytes) } != 0 {
                    bail!("MLX refused allocator limit");
                }
                if unsafe { ffi::mlx_set_cache_limit(&mut cache, 0) } != 0 {
                    let mut ignored = 0;
                    unsafe { ffi::mlx_set_memory_limit(&mut ignored, limit) };
                    bail!("MLX refused cache limit");
                }
                return Ok(Self {
                    previous: Some((limit, cache)),
                });
            }
            let _ = backend;
            bail!("--max-memory-gb requires the qualified MLX allocator; no silent memory-cap fallback");
        }
        Ok(Self {
            #[cfg(spqx_mlx)]
            previous: None,
        })
    }
}
impl Drop for MemoryLimit {
    fn drop(&mut self) {
        #[cfg(spqx_mlx)]
        if let Some((limit, cache)) = self.previous {
            let mut ignored = 0;
            unsafe {
                crate::backend::mlx::ffi::mlx_set_cache_limit(&mut ignored, cache);
                crate::backend::mlx::ffi::mlx_set_memory_limit(&mut ignored, limit);
            }
        }
    }
}
/// Current and process-lifetime peak MLX active allocations, when available.
pub fn usage(backend: Backend) -> Result<Option<(usize, usize)>> {
    #[cfg(spqx_mlx)]
    if backend == Backend::Mlx {
        let (mut active, mut peak) = (0, 0);
        unsafe {
            if crate::backend::mlx::ffi::mlx_get_active_memory(&mut active) != 0
                || crate::backend::mlx::ffi::mlx_get_peak_memory(&mut peak) != 0
            {
                bail!("MLX memory query failed");
            }
        }
        return Ok(Some((active, peak)));
    }
    let _ = backend;
    Ok(None)
}
