//! Tests of the public API.
use detour::{Error, RawDetour, Result, Threads, Transaction, TypedDetour, static_detour};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod common;

/// A runtime zero, which distinguishes otherwise identical functions (which
/// LLVM would merge, causing concurrent tests to hook the same function).
macro_rules! unique {
  () => {
    std::hint::black_box(0) * line!() as i32
  };
}

type FnAdd = extern "C" fn(i32, i32) -> i32;

#[inline(never)]
extern "C" fn sub_detour(x: i32, y: i32) -> i32 {
  std::hint::black_box(x) - y
}

mod raw {
  use super::*;

  #[test]
  fn basic() -> Result<()> {
    #[inline(never)]
    extern "C" fn add(x: i32, y: i32) -> i32 {
      std::hint::black_box(x) + y + unique!()
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { RawDetour::new(add as *const (), sub_detour as *const ())? };

    assert_eq!(add(10, 5), 15);
    assert!(!hook.is_enabled());

    // SAFETY: No other thread is executing `add`.
    unsafe { hook.enable()? };
    {
      assert!(hook.is_enabled());

      // The `add` function is hooked, but can be called using the trampoline
      // SAFETY: The trampoline shares the target's signature.
      let trampoline: FnAdd = unsafe { std::mem::transmute(hook.trampoline()) };

      assert_eq!(trampoline(10, 5), 15);
      assert_eq!(add(10, 5), 5);
    }
    // SAFETY: No other thread is executing `add`.
    unsafe { hook.disable()? };

    assert!(!hook.is_enabled());
    assert_eq!(add(10, 5), 15);
    Ok(())
  }

  #[test]
  fn reference_arguments() -> Result<()> {
    #[inline(never)]
    fn length(value: &str) -> usize {
      std::hint::black_box(value).len()
    }

    fn zero(_: &str) -> usize {
      0
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { RawDetour::new(length as *const (), zero as *const ())? };
    // SAFETY: No other thread is executing `length`.
    unsafe { hook.enable()? };
    assert_eq!(length("detour"), 0);

    // SAFETY: The trampoline shares the target's signature.
    let original: fn(&str) -> usize = unsafe { std::mem::transmute(hook.trampoline()) };
    assert_eq!(original("detour"), 6);
    Ok(())
  }

  #[test]
  fn drop_restores_target() -> Result<()> {
    #[inline(never)]
    extern "C" fn mul(x: i32, y: i32) -> i32 {
      std::hint::black_box(x) * y
    }

    {
      // SAFETY: The functions share the same signature.
      let hook = unsafe { RawDetour::new(mul as *const (), sub_detour as *const ())? };
      // SAFETY: No other thread is executing `mul`.
      unsafe { hook.enable()? };
      assert_eq!(mul(3, 3), 0);
    }

    assert_eq!(mul(3, 3), 9);
    Ok(())
  }

  /// The module containing a target may be unloaded before its detour is
  /// dropped.
  #[test]
  fn unmapped_target() -> Result<()> {
    use region::Protection;

    // A function returning 5
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    const CODE: &[u8] = &[0xB8, 0x05, 0x00, 0x00, 0x00, 0xC3];
    #[cfg(target_arch = "aarch64")]
    const CODE: &[u8] = &[0xA0, 0x00, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6];
    #[cfg(target_arch = "riscv64")]
    const CODE: &[u8] = &[0x13, 0x05, 0x50, 0x00, 0x67, 0x80, 0x00, 0x00];

    let mut memory = region::alloc(CODE.len(), Protection::READ_WRITE).unwrap();
    // SAFETY: The memory is exclusively owned, and at least a page.
    unsafe {
      memory
        .as_mut_ptr::<u8>()
        .copy_from_nonoverlapping(CODE.as_ptr(), CODE.len());
      region::protect(
        memory.as_ptr::<u8>(),
        memory.len(),
        Protection::READ_EXECUTE,
      )
      .unwrap();
    }

    // SAFETY: The target is never executed.
    let hook = unsafe { RawDetour::new(memory.as_ptr(), sub_detour as *const ())? };
    // SAFETY: See above.
    unsafe { hook.enable()? };
    drop(memory);

    // This fails even if other memory is mapped at the address by now
    // SAFETY: See above.
    assert!(unsafe { hook.disable() }.is_err());
    assert!(hook.is_enabled());
    drop(hook);
    Ok(())
  }

  #[cfg(target_pointer_width = "64")]
  #[test]
  fn distant_detour_uses_relay() -> Result<()> {
    #[inline(never)]
    extern "C" fn ret5() -> i32 {
      std::hint::black_box(5)
    }

    // Beyond ±2 GiB (x86-64), or ±128 MiB (AArch64)
    let distance = if cfg!(target_arch = "aarch64") {
      1 << 28
    } else {
      1 << 32
    };
    let far = common::far_ret10(ret5 as *const () as usize, distance);

    // SAFETY: Both functions share the same signature.
    let hook = unsafe { RawDetour::new(ret5 as *const (), far as *const ())? };
    // SAFETY: No other thread is executing `ret5`.
    unsafe { hook.enable()? };
    assert_eq!(ret5(), 10);

    // SAFETY: The trampoline shares the target's signature.
    let original: extern "C" fn() -> i32 = unsafe { std::mem::transmute(hook.trampoline()) };
    assert_eq!(original(), 5);

    // SAFETY: No other thread is executing `ret5`.
    unsafe { hook.disable()? };
    assert_eq!(ret5(), 5);
    Ok(())
  }

  #[test]
  fn many_detours() -> Result<()> {
    macro_rules! targets {
      ($($name:ident = $value:literal),*) => {{
        $(
          #[inline(never)]
          extern "C" fn $name(x: i32, y: i32) -> i32 {
            std::hint::black_box(x) + y + $value
          }
        )*
        [$($name as FnAdd),*]
      }};
    }

    let targets = targets!(
      a = 1,
      b = 2,
      c = 3,
      d = 4,
      e = 5,
      f = 6,
      g = 7,
      h = 8,
      i = 9,
      j = 10,
      k = 11,
      l = 12,
      m = 13,
      n = 14,
      o = 15,
      p = 16
    );
    let expected: Vec<_> = targets.iter().map(|target| target(1, 1)).collect();

    let hooks = targets
      .iter()
      // SAFETY: The functions share the same signature.
      .map(|target| unsafe { TypedDetour::<FnAdd>::new(*target, sub_detour) })
      .collect::<Result<Vec<_>>>()?;

    for hook in &hooks {
      // SAFETY: No other thread is executing the targets.
      unsafe { hook.enable()? };
    }

    for (index, (target, hook)) in targets.iter().zip(&hooks).enumerate() {
      assert_eq!(target(1, 1), 0);
      assert_eq!(hook.call(1, 1), expected[index]);
    }

    drop(hooks);
    let restored: Vec<_> = targets.iter().map(|target| target(1, 1)).collect();
    assert_eq!(restored, expected);
    Ok(())
  }
}

mod generic {
  use super::*;

  #[test]
  fn toggling_is_idempotent() -> Result<()> {
    #[inline(never)]
    extern "C" fn add(x: i32, y: i32) -> i32 {
      std::hint::black_box(x) + y + unique!()
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { TypedDetour::<FnAdd>::new(add, sub_detour)? };
    // SAFETY: No other thread is executing `add`.
    unsafe {
      hook.enable()?;
      hook.enable()?;
      assert_eq!(add(3, 1), 2);
      hook.disable()?;
      hook.disable()?;
    }
    assert_eq!(add(3, 1), 4);
    Ok(())
  }

  #[test]
  fn memory_is_reused() -> Result<()> {
    #[inline(never)]
    extern "C" fn add(x: i32, y: i32) -> i32 {
      std::hint::black_box(x) + y + unique!()
    }

    // Trampolines are released upon drop, so this must not exhaust memory
    for _ in 0..10_000 {
      // SAFETY: The functions share the same signature.
      let hook = unsafe { TypedDetour::<FnAdd>::new(add, sub_detour)? };
      // SAFETY: No other thread is executing `add`.
      unsafe { hook.enable()? };
      assert_eq!(add(3, 1), 2);
    }
    assert_eq!(add(3, 1), 4);
    Ok(())
  }

  #[test]
  fn concurrent_creation() {
    if common::is_translated() {
      eprintln!("skipped: concurrent code modification is unreliable under Rosetta 2");
      return;
    }

    macro_rules! targets {
      ($($name:ident = $value:literal),*) => {{
        $(
          #[inline(never)]
          extern "C" fn $name(x: i32, y: i32) -> i32 {
            std::hint::black_box(x) * y + $value
          }
        )*
        [$($name as FnAdd),*]
      }};
    }

    let targets = targets!(
      a = 100,
      b = 200,
      c = 300,
      d = 400,
      e = 500,
      f = 600,
      g = 700,
      h = 800
    );
    let threads: Vec<_> = targets
      .into_iter()
      .map(|target| {
        std::thread::spawn(move || -> Result<()> {
          for _ in 0..50 {
            // SAFETY: Each thread detours a distinct target.
            let hook = unsafe { TypedDetour::<FnAdd>::new(target, sub_detour)? };
            // SAFETY: See above.
            unsafe { hook.enable()? };
            assert_eq!(target(5, 2), 3);
            assert_eq!(hook.call(5, 2), hook.call(0, 0) + 10);
          }
          Ok(())
        })
      })
      .collect();

    for thread in threads {
      thread
        .join()
        .expect("thread panicked")
        .expect("detour failed");
    }
  }

  #[test]
  fn basic() -> Result<()> {
    #[inline(never)]
    extern "C" fn add(x: i32, y: i32) -> i32 {
      std::hint::black_box(x) + y + unique!()
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { TypedDetour::<FnAdd>::new(add, sub_detour)? };

    assert_eq!(add(10, 5), 15);
    assert_eq!(hook.call(10, 5), 15);
    // SAFETY: No other thread is executing `add`.
    unsafe { hook.enable()? };
    {
      assert_eq!(hook.call(10, 5), 15);
      assert_eq!(add(10, 5), 5);

      // SAFETY: The hook outlives the trampoline's use.
      let original = unsafe { hook.trampoline() };
      assert_eq!(original(10, 5), 15);
    }
    // SAFETY: No other thread is executing `add`.
    unsafe { hook.disable()? };
    assert_eq!(hook.call(10, 5), 15);
    assert_eq!(add(10, 5), 15);
    Ok(())
  }

  #[test]
  fn unsafe_target_with_safe_detour() -> Result<()> {
    #[inline(never)]
    unsafe extern "C" fn value() -> u64 {
      std::hint::black_box(1)
    }

    extern "C" fn detour() -> u64 {
      2
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe {
      TypedDetour::<unsafe extern "C" fn() -> u64>::new(value, detour as extern "C" fn() -> u64)?
    };
    // SAFETY: No other thread is executing `value`.
    unsafe {
      hook.enable()?;
      assert_eq!(value(), 2);
      assert_eq!(hook.call(), 1);
    }
    Ok(())
  }

  detour::signature! {
    struct Length(fn(&str) -> usize);
    pub(crate) struct First(pub(crate) for<'a> unsafe extern "C" fn(&'a [u8; 3], usize) -> &'a u8);
  }

  #[test]
  fn reference_arguments() -> Result<()> {
    #[inline(never)]
    fn length(value: &str) -> usize {
      std::hint::black_box(value).len() + unique!() as usize
    }

    fn double(value: &str) -> usize {
      value.len() * 2
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { TypedDetour::new(Length(length), Length(double))? };
    // SAFETY: No other thread is executing `length`.
    unsafe { hook.enable()? };
    assert_eq!(length("abc"), 6);

    assert_eq!(hook.original().call("abc"), 3);

    // SAFETY: The trampoline is not used after the detour is dropped.
    let trampoline = unsafe { hook.trampoline() };
    assert_eq!(trampoline.call("abc"), 3);
    assert_eq!((trampoline.0)("abcd"), 4);
    Ok(())
  }

  #[test]
  fn returned_references() -> Result<()> {
    #[inline(never)]
    unsafe extern "C" fn nth(values: &[u8; 3], index: usize) -> &u8 {
      &std::hint::black_box(values)[index]
    }

    unsafe extern "C" fn last(values: &[u8; 3], _: usize) -> &u8 {
      &values[2]
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { TypedDetour::new(First(nth), First(last))? };
    let values = [1, 2, 3];
    // SAFETY: No other thread is executing `nth`, and it has no preconditions.
    unsafe {
      hook.enable()?;
      assert_eq!(*nth(&values, 0), 3);
      assert_eq!(*hook.original().call(&values, 0), 1);
    }
    Ok(())
  }

  #[test]
  fn original_of_function_pointers() -> Result<()> {
    #[inline(never)]
    fn square(value: i32) -> i32 {
      std::hint::black_box(value) * value + unique!()
    }

    fn negate(value: i32) -> i32 {
      -value
    }

    // SAFETY: The functions share the same signature.
    let hook = unsafe { TypedDetour::<fn(i32) -> i32>::new(square, negate)? };
    // SAFETY: No other thread is executing `square`.
    unsafe { hook.enable()? };
    let original = hook.original();
    assert_eq!((square(3), original.call(3), hook.call(3)), (-3, 9, 9));
    Ok(())
  }

  // Conditional attributes apply to the generated implementations too
  detour::signature! {
    #[cfg(any())]
    struct Removed(fn(&str));

    #[cfg_attr(all(), cfg(any()))]
    struct RemovedByCfgAttr(fn(&Missing));

    #[cfg_attr(all(), cfg_attr(all(), cfg(any())))]
    struct RemovedByNestedCfgAttr(fn(&Missing));

    #[cfg_attr(all(), allow(dead_code), cfg_attr(any(), cfg(any())))]
    struct KeptByNestedCfgAttr(fn(&str));

    #[cfg_attr(all(), allow(dead_code), cfg(all()))]
    #[cfg_attr(any(), derive(PartialEq))]
    struct Kept(fn(&str));
  }

  #[test]
  fn is_send_and_sync() {
    fn assert<T: Send + Sync>() {}
    assert::<TypedDetour<fn()>>();
    assert::<RawDetour>();
    assert::<super::statik::DetourAdd>();
  }
}

mod statik {
  use super::*;

  #[inline(never)]
  unsafe extern "C" fn add(x: i32, y: i32) -> i32 {
    std::hint::black_box(x) + y + unique!()
  }

  #[inline(never)]
  fn counter(value: u64) -> u64 {
    std::hint::black_box(value)
  }

  #[inline(never)]
  extern "system" fn negate(value: i64, scale: i64) -> i64 {
    -std::hint::black_box(value) * scale
  }

  static_detour! {
    #[doc = "Test with attributes"]
    pub static DetourAdd: unsafe extern "C" fn(i32, i32) -> i32;
    static DetourCounter: fn(u64) -> u64;
    pub(crate) static DetourNegate: extern "system" fn(i64, i64,) -> i64;
    static DetourUninitialized: fn();
  }

  #[test]
  fn basic() -> Result<()> {
    // SAFETY: No other thread is executing `add`.
    unsafe {
      DetourAdd.initialize(add, |x, y| x - y)?;

      assert_eq!(add(10, 5), 15);
      assert!(!DetourAdd.is_enabled());

      DetourAdd.enable()?;
      {
        assert!(DetourAdd.is_enabled());
        assert_eq!(DetourAdd.call(10, 5), 15);
        assert_eq!(add(10, 5), 5);
      }
      DetourAdd.disable()?;

      assert!(!DetourAdd.is_enabled());
      assert_eq!(DetourAdd.call(10, 5), 15);
      assert_eq!(add(10, 5), 15);

      assert!(matches!(
        DetourAdd.initialize(add, |x, y| x * y),
        Err(Error::AlreadyInitialized)
      ));
    }
    Ok(())
  }

  #[test]
  fn stateful_closures() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();

    // SAFETY: No other thread is executing `counter`.
    unsafe {
      DetourCounter
        .initialize(counter, move |value| {
          counted.fetch_add(1, Ordering::SeqCst);
          // The original can be called from within the detour
          DetourCounter.call(value) * 2
        })?
        .enable()?;
    }

    assert_eq!(counter(4), 8);
    assert_eq!(counter(5), 10);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    DetourCounter.set_detour(|value| value + 1);
    assert_eq!(counter(4), 5);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // SAFETY: No other thread is executing `counter`.
    unsafe { DetourCounter.disable()? };
    assert_eq!(counter(4), 4);
    Ok(())
  }

  #[test]
  fn system_abi_and_trailing_comma() -> Result<()> {
    // SAFETY: No other thread is executing `negate`.
    unsafe { DetourNegate.initialize(negate, |x, y| x + y)?.enable()? };
    assert_eq!(negate(2, 3), 5);
    assert_eq!(DetourNegate.call(2, 3), -6);

    // The trampoline can be passed around as a plain function pointer
    let original: extern "system" fn(i64, i64) -> i64 = DetourNegate.trampoline().unwrap();
    assert_eq!(original(2, 3), -6);
    Ok(())
  }

  static_detour! {
    static DetourLength: fn(&str) -> usize;
    static DetourSuffix: for<'a> fn(&'a str, &str) -> &'a str;
  }

  #[test]
  fn reference_arguments() -> Result<()> {
    #[inline(never)]
    fn length(value: &str) -> usize {
      std::hint::black_box(value).len() + unique!() as usize
    }

    // SAFETY: No other thread is executing `length`.
    unsafe {
      DetourLength
        .initialize(length, |value| DetourLength.call(value) * 2)?
        .enable()?;
    }
    assert_eq!(length("abc"), 6);

    // The arguments are not required to be `'static`
    let owned = String::from("abcd");
    assert_eq!(length(&owned), 8);

    DetourLength.set_detour(str::len);
    assert_eq!(length("abc"), 3);

    let original: fn(&str) -> usize = DetourLength.trampoline().unwrap();
    assert_eq!(original("ab"), 2);
    Ok(())
  }

  #[test]
  fn returned_references() -> Result<()> {
    #[inline(never)]
    fn suffix<'a>(value: &'a str, separator: &str) -> &'a str {
      // Every argument must be used; otherwise the optimizer may omit it
      // from calls, and the detour would receive an undefined value
      &std::hint::black_box(value)[std::hint::black_box(separator).len()..]
    }

    // SAFETY: No other thread is executing `suffix`.
    unsafe {
      DetourSuffix
        .initialize(suffix, |value, separator| {
          value.rsplit(separator).next().unwrap_or(value)
        })?
        .enable()?;
    }

    let text = String::from("a.b.c");
    let result = {
      let separator = String::from(".");
      suffix(&text, &separator)
    };
    assert_eq!(result, "c");
    assert_eq!(DetourSuffix.call(&text, "."), ".b.c");
    Ok(())
  }

  static_detour! {
    static DetourNested: fn(u64) -> u64;
  }

  #[test]
  fn non_reentrant_detours() -> Result<()> {
    #[inline(never)]
    fn nested(value: u64) -> u64 {
      // The target may unwind, so its callers expect the detour to as well
      assert_ne!(std::hint::black_box(value), u64::MAX);
      value + unique!() as u64
    }

    // The closure calls the target itself, e.g. as a detour of `malloc`
    // would by allocating
    // SAFETY: No other thread is executing `nested`.
    unsafe {
      DetourNested
        .initialize(nested, |value| {
          if value == 0 {
            0
          } else {
            nested(value - 1) + 100
          }
        })?
        .enable()?;
    }
    assert_eq!(nested(3), 300);

    // Nested calls on the same thread call the original function
    DetourNested.set_reentrant(false)?;
    assert_eq!(nested(3), 102);
    assert_eq!(nested(0), 0);

    // Other threads still call the closure
    DetourNested.set_detour(|value| match value {
      0 => 0,
      3 => std::thread::spawn(|| nested(2)).join().unwrap() + nested(value - 1) * 1000,
      _ => nested(value - 1) + 100,
    });
    assert_eq!(nested(3), 2101);

    // The closure is invoked again once it returns, also by unwinding
    DetourNested.set_detour(|value| {
      if value == 1 {
        panic!()
      } else {
        nested(value) + 100
      }
    });
    assert!(std::panic::catch_unwind(|| nested(1)).is_err());
    assert_eq!(nested(4), 104);

    DetourNested.set_reentrant(true)?;
    DetourNested.set_detour(|value| {
      if value == 0 {
        0
      } else {
        nested(value - 1) + 100
      }
    });
    assert_eq!(nested(3), 300);
    Ok(())
  }

  // Generated names do not shadow those of the signature
  #[allow(non_camel_case_types, dead_code)]
  struct Closure;
  #[allow(dead_code)]
  struct Function;

  static_detour! {
    static DetourShadowing: fn(&Closure, Function) -> Closure;

    #[cfg(any())]
    static DetourRemoved: fn(&Missing);

    #[cfg_attr(all(), cfg_attr(all(), cfg(any())))]
    static DetourRemovedByNestedCfgAttr: fn(&Missing);
  }

  #[test]
  fn generated_names_do_not_shadow_arguments() {
    DetourShadowing.set_detour(|_, _| Closure);
  }

  #[test]
  fn handles_can_be_grouped() {
    let handles: [&dyn detour::Detour; 2] = [&DetourUninitialized, &DetourShadowing];
    let mut transaction = detour::Transaction::new();
    for handle in handles {
      transaction.enable(handle);
    }
    // SAFETY: Uninitialized detours are rejected before any code is modified.
    let result = unsafe { transaction.commit(detour::Threads::None) };
    assert_eq!(result, Err(Error::NotInitialized));
  }

  #[test]
  fn handles_are_copy() {
    fn enabled(detour: impl detour::Detour + Copy + std::fmt::Debug) -> String {
      format!("{detour:?}")
    }
    assert!(enabled(DetourUninitialized).contains("StaticDetour"));
  }

  #[test]
  fn uninitialized() {
    assert!(!DetourUninitialized.is_enabled());
    // SAFETY: The detour is not initialized.
    let result = unsafe { DetourUninitialized.enable() };
    assert!(matches!(result, Err(Error::NotInitialized)));
    assert!(std::panic::catch_unwind(|| DetourUninitialized.call()).is_err());
    assert!(DetourUninitialized.trampoline().is_none());
  }
}

/// Toggles a detour whilst another thread continuously calls the target.
///
/// A single AArch64 instruction is replaced atomically, so this is safe; on
/// x86 the patch is not guaranteed to be atomic.
#[cfg(target_arch = "aarch64")]
#[test]
fn toggle_whilst_executing() -> Result<()> {
  use std::sync::atomic::AtomicBool;

  #[inline(never)]
  extern "C" fn ret1() -> i32 {
    std::hint::black_box(1)
  }

  extern "C" fn ret2() -> i32 {
    2
  }

  // SAFETY: The functions share the same signature.
  let hook = unsafe { TypedDetour::<extern "C" fn() -> i32>::new(ret1, ret2)? };
  let done = Arc::new(AtomicBool::new(false));

  let calls = Arc::new(AtomicUsize::new(0));

  let worker = std::thread::spawn({
    let (done, calls) = (done.clone(), calls.clone());
    move || {
      let mut results = [0usize; 3];
      while !done.load(Ordering::Relaxed) {
        results[ret1() as usize] += 1;
        calls.fetch_add(1, Ordering::Relaxed);
      }
      results
    }
  });

  // Ensure the worker is executing the target before it is patched
  while calls.load(Ordering::Relaxed) == 0 {
    std::thread::yield_now();
  }

  for _ in 0..200 {
    // SAFETY: Replacing a single instruction is atomic on AArch64.
    unsafe {
      hook.enable()?;
      hook.disable()?;
    }
  }

  done.store(true, Ordering::Relaxed);
  let results = worker.join().expect("worker thread panicked");
  // Every call must return either the original, or the detoured, result
  assert_eq!(results[0], 0);
  assert!(results[1] + results[2] > 0);
  Ok(())
}

#[test]
fn detours_can_be_grouped() -> Result<()> {
  use detour::Detour;

  static_detour! {
    static Grouped: fn(i32) -> i32;
  }

  #[inline(never)]
  fn add5(value: i32) -> i32 {
    std::hint::black_box(value) + 5 + unique!()
  }

  // SAFETY: The functions share the same signature.
  let typed = unsafe { TypedDetour::<fn(i32) -> i32>::new(add5, |value| value)? };
  // SAFETY: No other thread is executing `add5`.
  unsafe { typed.enable()? };

  // The inherent methods remain typed with the trait in scope
  let handle = &Grouped;
  let _: Option<fn(i32) -> i32> = handle.trampoline();

  let detours: [&dyn Detour; 2] = [&Grouped, &typed];
  assert_eq!(detours.map(|detour| detour.is_enabled()), [false, true]);
  Ok(())
}

#[test]
fn detours_of_the_same_target_are_chained() -> Result<()> {
  use detour::Detour;

  static_detour! {
    static First: fn(i32) -> i32;
    static Second: fn(i32) -> i32;
    static Third: fn(i32) -> i32;
  }

  #[inline(never)]
  fn digits(value: i32) -> i32 {
    std::hint::black_box(value) + unique!()
  }

  // Each detour appends its digit, and calls its original function
  // SAFETY: The closures share the signature of `digits`.
  unsafe {
    First.initialize(digits, |value| First.call(value * 10 + 1))?;
    Second.initialize(digits, |value| Second.call(value * 10 + 2))?;
    Third.initialize(digits, |value| Third.call(value * 10 + 3))?;
  }
  let detours: [&dyn Detour; 3] = [&First, &Second, &Third];
  let orders = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
  ];

  // The digits of the enabled detours, the most recently enabled first
  let expected = |enabled: &[usize]| {
    enabled
      .iter()
      .rev()
      .fold(0, |value, &index| value * 10 + index as i32 + 1)
  };

  for enable in orders {
    for disable in orders {
      let mut enabled = Vec::new();
      for index in enable {
        let mut transaction = Transaction::new();
        transaction.enable(detours[index]);
        // SAFETY: No other thread is executing `digits`.
        unsafe { transaction.commit(Threads::None)? };
        enabled.push(index);
        assert_eq!(digits(0), expected(&enabled));
      }

      for index in disable {
        let mut transaction = Transaction::new();
        transaction.disable(detours[index]);
        // SAFETY: See above.
        unsafe { transaction.commit(Threads::None)? };
        enabled.retain(|&other| other != index);
        assert_eq!(
          digits(0),
          expected(&enabled),
          "enabled {enable:?}, disabled {disable:?}"
        );
      }
    }
  }
  Ok(())
}
