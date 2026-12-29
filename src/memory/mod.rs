//! Memory primitives: querying, patching existing code, and allocating new
//! executable memory close to a given address.

pub(crate) use self::alloc::{CodeBlock, allocate_near};

use crate::error::{Error, Result};
use crate::hook::Registry;
use crate::sync::Mutex;
use core::ops::DerefMut;

mod alloc;
#[cfg(target_vendor = "apple")]
mod apple;

/// Serializes all code modifications performed by this crate, and guards the
/// registry of detoured targets.
///
/// Creating, enabling, and disabling detours all read or write code that other
/// detours may also touch (e.g. two detours sharing a target, or relocated
/// code residing in a shared page).
static PATCH_LOCK: Mutex<Registry> = Mutex::new(Registry::new());

/// Acquires the global patch lock, which is held until the guard is dropped.
#[must_use]
pub(crate) fn patch_lock() -> impl DerefMut<Target = Registry> {
  PATCH_LOCK.lock()
}

/// Returns whether `address` resides in executable memory.
pub(crate) fn is_executable(address: *const ()) -> Result<bool> {
  match region::query(address) {
    Ok(region) => Ok(region.is_executable()),
    Err(region::Error::UnmappedRegion) => Ok(false),
    Err(error) => Err(Error::from_region(error)),
  }
}

/// Returns the number of contiguous, readable bytes at `address` (at most
/// `max`).
pub(crate) fn readable_len(address: usize, max: usize) -> usize {
  let Ok(regions) = region::query_range(address as *const u8, max) else {
    return 0;
  };

  let end = address.saturating_add(max);
  let mut cursor = address;

  for region in regions {
    let Ok(region) = region else { break };
    let range = region.as_range();

    if range.start > cursor || !region.is_readable() {
      break;
    }

    cursor = range.end;
    if cursor >= end {
      break;
    }
  }

  cursor.min(end).saturating_sub(address)
}

/// Copies `bytes` to `destination` without calling into `memcpy`.
///
/// Code modifications may happen while memory is temporarily non-executable,
/// or while a hooked function is being redirected. Using a plain volatile
/// loop ensures no (possibly hooked) library routine is invoked meanwhile.
///
/// # Safety
///
/// `destination` must be valid for writes of `bytes.len()` bytes.
pub(crate) unsafe fn copy_code(destination: *mut u8, bytes: &[u8]) {
  // A single, aligned store cannot be observed partially by other threads
  // (e.g. a 4-byte AArch64 branch, or a 5-byte x86 jump within a word).
  const WORD: usize = size_of::<usize>();
  let offset = destination as usize % WORD;
  if !bytes.is_empty() && offset + bytes.len() <= WORD {
    let word = destination.wrapping_sub(offset).cast::<usize>();
    // SAFETY: The aligned word containing the destination range is part of
    // the same page, which the caller guarantees to be readable & writable.
    unsafe {
      let mut value = word.read_volatile().to_ne_bytes();
      value[offset..offset + bytes.len()].copy_from_slice(bytes);
      word.write_volatile(usize::from_ne_bytes(value));
    }
    return;
  }

  for (index, byte) in bytes.iter().enumerate() {
    // SAFETY: The caller guarantees that the destination range is writable.
    unsafe { destination.add(index).write_volatile(*byte) };
  }
}

/// The protection of the pages spanned by a code patch.
///
/// It is queried in advance, since querying may allocate (e.g. by parsing
/// `/proc/self/maps`), which is prohibited whilst threads are suspended.
pub(crate) struct Protections {
  regions: [(usize, usize, region::Protection); 2],
  count: usize,
}

impl Protections {
  /// Queries the protection of the pages spanned by `len` bytes at `address`.
  ///
  /// This fails unless all of them are readable, e.g. if the module containing
  /// the code has been unloaded.
  pub fn query(address: *const u8, len: usize) -> Result<Self> {
    let start = region::page::floor(address) as usize;
    let end = region::page::ceil(address.wrapping_add(len)) as usize;

    let mut protections = Protections {
      regions: [(0, 0, region::Protection::NONE); 2],
      count: 0,
    };

    let regions =
      region::query_range(start as *const u8, end - start).map_err(Error::from_region)?;
    let mut cursor = start;
    for region in regions {
      let region = region.map_err(Error::from_region)?;
      let range = region.as_range();
      let (lower, upper) = (range.start.max(start), range.end.min(end));

      // Unmapped memory is not reported, but results in a gap
      if lower != cursor || !region.is_readable() {
        break;
      }
      cursor = upper;

      // A patch is smaller than a page, so it spans at most two regions
      let slot = protections
        .regions
        .get_mut(protections.count)
        .ok_or(Error::PatchAreaTooSmall)?;
      *slot = (lower, upper - lower, region.protection());
      protections.count += 1;
    }

    if cursor < end {
      return Err(Error::from_region(region::Error::UnmappedRegion));
    }
    Ok(protections)
  }

  fn iter(&self) -> impl Iterator<Item = &(usize, usize, region::Protection)> {
    self.regions[..self.count].iter()
  }
}

/// Overwrites existing (typically read-only) code at `address` with `bytes`.
///
/// The memory protection is restored to `protections` afterwards, and the
/// instruction cache is invalidated for the modified range. The code may have
/// been written even if an error is returned (e.g. if the protection could
/// not be restored). This does not
/// allocate, so it may be used whilst other threads are suspended.
///
/// # Safety
///
/// The caller must guarantee that the modification leaves the process in a
/// consistent state, i.e. that `address` points to code that may be replaced.
pub(crate) unsafe fn patch_code(
  address: *mut u8,
  bytes: &[u8],
  protections: &Protections,
) -> Result<()> {
  #[cfg(test)]
  {
    let failing = FAIL_BEFORE_WRITE.replace(FAIL_BEFORE_WRITE.get() >> 1);
    if failing & 1 != 0 {
      return Err(Error::Memory(crate::error::OsError::other("simulated failure")));
    }
  }

  // SAFETY: The requested protection is a superset of the existing one.
  let result = match unsafe {
    region::protect(address, bytes.len(), region::Protection::READ_WRITE_EXECUTE)
  } {
    Ok(()) => {
      // SAFETY: The range was just made writable.
      unsafe { copy_code(address, bytes) };
      protections.iter().try_for_each(|&(base, len, protection)| {
        // SAFETY: Restores the protection the pages had previously.
        unsafe { region::protect(base as *const u8, len, protection) }.map_err(Error::from_region)
      })
    },
    // SAFETY: Forwarded from the caller.
    #[cfg(target_vendor = "apple")]
    Err(_) => unsafe {
      let protection = protections.iter().next().map_or(region::Protection::READ_EXECUTE, |r| r.2);
      apple::patch_code(address, bytes, protection)
    },
    #[cfg(not(target_vendor = "apple"))]
    Err(error) => Err(Error::from_region(error)),
  };

  #[cfg(test)]
  let result = result.and_then(|()| match FAIL_AFTER_WRITE.get() {
    Some(0) => Err(Error::Memory(crate::error::OsError::other("simulated failure"))),
    count => {
      FAIL_AFTER_WRITE.set(count.map(|count| count - 1));
      Ok(())
    },
  });

  // The code may have been written despite an error, and flushing unmodified
  // code is harmless
  flush_instruction_cache(address, bytes.len());
  result
}

#[cfg(test)]
std::thread_local! {
  /// Fails code patches (for the current thread) after the code is written,
  /// as if the protection could not be restored, once the given number of
  /// patches has succeeded.
  pub(crate) static FAIL_AFTER_WRITE: core::cell::Cell<Option<usize>> = const { core::cell::Cell::new(None) };

  /// Fails code patches (for the current thread) before the code is written:
  /// bit `n` fails the `n`-th subsequent patch.
  pub(crate) static FAIL_BEFORE_WRITE: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Ensures that modified code is visible to instruction fetches.
pub(crate) fn flush_instruction_cache(address: *const u8, len: usize) {
  #[cfg(windows)]
  {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: Flushing an arbitrary range of the current process is benign.
    unsafe { FlushInstructionCache(GetCurrentProcess(), address.cast(), len) };
  }

  #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
  {
    unsafe extern "C" {
      fn sys_icache_invalidate(start: *mut core::ffi::c_void, len: usize);
    }

    // SAFETY: Invalidating an arbitrary mapped range is benign.
    unsafe { sys_icache_invalidate(address.cast_mut().cast(), len) };
  }

  #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple"), not(windows)))]
  // SAFETY: Cache maintenance by virtual address is permitted at EL0 on all
  // supported operating systems (this mirrors compiler-rt's
  // `__clear_cache`).
  unsafe {
    aarch64_clear_cache(address as usize, len)
  };

  #[cfg(all(target_arch = "riscv64", target_os = "linux"))]
  {
    // `FENCE.I` only synchronizes the current hart; the system call (which
    // `libc` does not define) synchronizes all of them.
    const SYS_RISCV_FLUSH_ICACHE: libc::c_long = 259;
    // SAFETY: Flushing an arbitrary range of the current process is benign.
    unsafe {
      core::arch::asm!("fence.i", options(nostack));
      libc::syscall(SYS_RISCV_FLUSH_ICACHE, address, address.wrapping_add(len), 0);
    }
  }

  // x86 and x86-64 keep instruction caches coherent with data writes.
  let _ = (address, len);
}

/// Cleans the data cache and invalidates the instruction cache for a range.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple"), not(windows)))]
unsafe fn aarch64_clear_cache(start: usize, len: usize) {
  use core::arch::asm;

  let end = start + len;
  let ctr: u64;
  // SAFETY: CTR_EL0 is readable from user space.
  unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };

  // IDC: data cache clean to the point of unification is not required.
  if ctr & (1 << 28) == 0 {
    let line = 4usize << ((ctr >> 16) & 0xF);
    let mut address = start & !(line - 1);
    while address < end {
      // SAFETY: Cleaning a cache line has no architectural side effects.
      unsafe { asm!("dc cvau, {}", in(reg) address, options(nostack)) };
      address += line;
    }
  }
  // SAFETY: Barrier.
  unsafe { asm!("dsb ish", options(nostack)) };

  // DIC: instruction cache invalidation is not required.
  if ctr & (1 << 29) == 0 {
    let line = 4usize << (ctr & 0xF);
    let mut address = start & !(line - 1);
    while address < end {
      // SAFETY: Invalidating a cache line has no architectural side effects.
      unsafe { asm!("ic ivau, {}", in(reg) address, options(nostack)) };
      address += line;
    }
    // SAFETY: Barrier.
    unsafe { asm!("dsb ish", options(nostack)) };
  }
  // SAFETY: Barrier.
  unsafe { asm!("isb", options(nostack)) };
}

#[cfg(test)]
mod tests {
  use super::*;
  use region::Protection;

  #[test]
  fn protections_require_readable_memory() {
    let query = |address: usize| Protections::query(address as *const u8, 8);
    // The first page is never mapped
    assert!(query(8).is_err());

    let page = region::page::size();
    let memory = region::alloc(page * 2, Protection::READ_WRITE).unwrap();
    let base = memory.as_ptr::<u8>() as usize;
    assert!(query(base + page - 4).is_ok());

    // SAFETY: The memory is exclusively owned, and not referenced.
    unsafe { region::protect((base + page) as *const u8, page, Protection::NONE) }.unwrap();
    assert!(query(base + page - 8).is_ok());
    assert!(query(base + page - 4).is_err());
  }
}
