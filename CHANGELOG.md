# Changelog

## [Unreleased]

### Added

- `ContextDetour`: a detour of any instruction, not only the entry of a function
  (a mid-function detour). Its closure is called with the general-purpose
  registers & flags (a `Context`), which it may modify, whilst all other
  state is preserved (including the vector registers; on x86, the state saved
  by `XSAVE`, if supported). Supported on x86, x86-64, AArch64 & RISC-V 64.
- `set_reentrant` for static detours. A non-reentrant detour forwards calls
  of the target made from within its closure, on the same thread, to the
  original function (e.g. a detour of `malloc` that allocates). Supported on
  Linux, Android, Apple platforms & Windows, also without `std`; elsewhere,
  it fails with `Error::ThreadsUnsupported`.
- The `custom_abi` & `mid_function` examples: detours of a function with a
  non-standard calling convention, and of an instruction in the middle of a
  function, through `extern "custom"` shims (Rust 1.100+, behind the
  example-only `custom-abi` feature).

### Fixed

- On x86-64, calling a detour's original function (its trampoline)
  clobbered R11. This was harmless when detouring the entry of a function,
  but not for a mid-function detour. The trampoline now jumps through a
  RIP-relative operand instead.
- Creating a detour within the instructions overwritten by an enabled detour
  (e.g. a few bytes into a detoured function, on x86) succeeded, but crashed
  once called. It now fails with `Error::TargetModified`.
- On x86, a target whose code branches back into the overwritten instructions
  (e.g. a loop starting within the first five bytes) was accepted, but its
  original function could not be called. It is now rejected with
  `Error::UnsupportedInstruction`, as on RISC-V.
- Disabling or dropping an enabled detour crashed if its target was no longer
  mapped (e.g. the library containing it was unloaded). Disabling it now fails
  with `Error::Memory`, and dropping it leaks its generated code.
- The instruction cache was not flushed if the code was written, but its
  memory protection could not be restored.
- On Linux and Android, the suspend signal is handled on the thread's alternate
  signal stack, if any, since its regular stack may be too small (e.g. those of
  goroutines).

### Changed

- `RawDetour::new` documents its contract for any instruction, not only the
  entry of a function: no other code may branch into the overwritten
  instructions, and the scratch register (X16 on AArch64, T1 on RISC-V) may
  be clobbered. On x86, no register is clobbered.

## [0.11.1] - 2026-11-09

### Fixed

- AArch64 targets patched with an absolute jump (e.g. functions in the dyld
  shared cache, such as `getpid` on macOS 26) were rejected with
  `Error::UnsupportedInstruction` if an immediate resembled `X16` (e.g.
  `ADRP X9, ..`). Register fields are now identified per encoding.

## [0.11.0] - 2026-11-09

RISC-V 64 support, and chained detours of the same target.

### Added

- RISC-V 64 support on Linux (`riscv64gc`, glibc & musl), including
  compressed instructions, relays for detours beyond ±2 GiB, and thread
  suspension. Tested in CI under QEMU.
- `Detour::is_enabled`, so detours grouped as `&dyn Detour` can be
  inspected.

### Changed

- Detours of the same target are chained, and can be enabled and disabled in
  any order (previously, they had to be disabled in reverse order). The
  target calls the most recently enabled detour, whose original function is
  the detour enabled before it. Detours created whilst another detour of the
  same target is enabled now share its original code, and
  `Error::TargetModified` is only returned if a third party modified it.
- The trampoline of a detour is a jump to its original function, which may
  change as other detours of the same target are enabled or disabled.

### Fixed

- AArch64 targets relocating `FEAT_PAuth_LR` instructions (e.g. `PACIASPPC`,
  which signs the return address using its own address) are rejected with
  `Error::UnsupportedInstruction`, instead of being relocated verbatim.
- Suspending a thread listed more than once in `Threads::Only` timed out on
  Linux & Android.
- A static detour could be enabled and called by another thread whilst it was
  being initialized, before its closure was set (aborting the process).
- If code was patched, but its memory protection could not be restored, the
  detour was considered unchanged. It was neither reverted by a transaction,
  nor disabled when dropped, so its trampoline could be released whilst still
  in use.

## [0.10.0] - 2026-09-30

Thread-safe transactions with EIP relocation, and support for reference
arguments.

### Added

- `Transaction`, which enables and disables several detours at once. It is
  applied completely or not at all, and can suspend other threads (`Threads`)
  whilst code is patched, moving any executing the patched instructions
  (EIP relocation). Thread suspension is supported on Windows, Apple
  platforms, Linux and Android (using a real-time signal, see
  `linux::set_suspend_signal`).
- `Detour`, a trait implemented by all detour types.
- `Error::ThreadNotRelocatable`, `Error::ThreadsUnsupported` &
  `Error::Thread`.
- Support for signatures with references (e.g. `fn(&str) -> usize`), also
  with explicit lifetimes (`for<'a> fn(&'a str) -> &'a str`). Static detours
  support them as is; for `TypedDetour`, the new `signature!` macro defines a
  type implementing `Function` for such a signature.
- `TypedDetour::original`, returning the original function borrowed from the
  detour (`Original` for function pointers), for any signature:
  `hook.original().call(..)`. Obtaining it is safe, and so is calling it,
  unless the signature is `unsafe`.
- `TypedDetour::trampoline` & a `trampoline` method for static detours,
  returning the original function.
- `Transaction::enable` & `disable` accept unsized detours, so different
  detours can be grouped as `&dyn Detour`.
- `OsError::raw_mach_error`.
- `Clone`, `PartialEq` & `Eq` for `Error`.

### Changed

- Renamed `MemoryError` to `OsError`.
- Renamed `GenericDetour` to `TypedDetour`.
- Renamed error variants: `InvalidCode` to `InvalidInstruction`,
  `NoPatchArea` to `PatchAreaTooSmall`, and `OutOfMemory` to
  `NoNearbyMemory`.
- `static_detour!` defines a zero-sized, `Copy` handle type per static, named
  after it, with all of its methods (see `example::Example` in the
  documentation). `StaticDetour` is no longer public.
- `TypedDetour::call` is now documented (shown once, for `fn(A) -> Ret`).
- `Function` has an `Original` associated type.
- Static detours no longer take a lock nor clone an `Arc` per call. A replaced
  closure is released once no call is executing.

- `Function` & `HookableWith` are sealed.
- The `no_std` feature is only required on x86 (to configure `iced-x86`);
  elsewhere, disabling `std` suffices. The `spin` dependency was removed.

### Removed

- `Function::Arguments`, `Function::Output` & `Function::Closure`.
- `From<region::Error>` & `From<OsError>` implementations, keeping `region` a private
  dependency.

## [0.9.0] - 2026-09-23

A comprehensive overhaul of the library.

### Added

- `#![no_std]` support (with `alloc`), using the `no_std` feature.
- Examples of hooking a program from its start: `early_hook` (loaded via
  `LD_PRELOAD` / `DYLD_INSERT_LIBRARIES`) and `launch_suspended` (Windows)
  (#34).
- AArch64 support (Linux, macOS & Windows), including relays for detours
  beyond ±128 MiB, relocation of all PC-relative instructions, and awareness
  of BTI & PAC landing pads.
  If no memory is available within ±128 MiB of the target (e.g. functions
  in the dyld shared cache), an absolute jump is patched instead.
- Support for Apple silicon, where code pages are patched by remapping (code
  signing prevents making `__TEXT` writable), and trampolines are allocated
  using `MAP_JIT`.
- Support for x86-64 macOS without linker workarounds (`-segprot`).
- Support for systems enforcing W^X (executable memory is re-protected when
  written to, if read-write-execute mappings are refused).
- `static_detour!` supports trailing commas in argument lists (#30).
- `extern "C-unwind"`, `"system-unwind"`, `"sysv64"` function pointers.
- `Error::TargetModified`, returned instead of overwriting code modified by a
  third party (e.g. another detour of the same target).
- GitHub Actions CI for Linux, Windows & macOS on x86, x86-64 & AArch64.

### Changed

- **Works on stable Rust** (1.85+); the `nightly` feature has been removed
  (#35, #39, #47).
- Instruction decoding & relocation uses `iced-x86` instead of the
  unmaintained, C-based `libudis86-sys` (#42). As a result, `loop`/`jrcxz`
  instructions and branches within the prolog are now relocated.
- Mach VM calls (macOS & iOS) use `mach2` (`>=0.4.2, <0.8`, shared with
  `region`).
- Executable memory is allocated using `mmap` hints (Unix) & `VirtualAlloc`
  (Windows) instead of `mmap-fixed` (#32) and `slice-pool`, never replacing
  existing mappings.
- Static detour closures must be `Send + Sync`.
- The `Function` trait has a new associated type, `Closure`.
- `RawDetour::trampoline` returns `*const ()`.
- `Error::RegionFailure` was replaced by `Error::Memory(MemoryError)`, which is
  convertible into `std::io::Error`, and `Error` is `#[non_exhaustive]`.
- Calling-convention specific function pointers are restricted to the
  architectures that support them.
- The crate uses the 2024 edition.

### Fixed

- Detours were never disabled when dropped in release builds.
- Replacing a static detour's closure could free it whilst in use by another
  thread.
- Trampolines & relays were freed whilst still referenced by a target that
  failed to be restored.
- The instruction cache is invalidated after code is modified.
- Relocated instructions reading the patched bytes (RIP-relative) are rejected
  instead of silently reading the detour jump.
- Position-independent i686 code (`call next; pop reg`) observed the
  trampoline's address.

### Removed

- `Function::Arguments`, `Function::Output` & `Function::Closure`.
- Dependencies: `cfg-if`, `generic-array`, `lazy_static`, `libudis86-sys`,
  `mmap-fixed`, `slice-pool`, `matches` & `winapi`.

[unreleased]: https://github.com/darfink/detour-rs/compare/v0.11.1...HEAD
[0.11.1]: https://github.com/darfink/detour-rs/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/darfink/detour-rs/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/darfink/detour-rs/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/darfink/detour-rs/compare/v0.8.0...v0.9.0
