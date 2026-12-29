//! x86 and x86-64 support, built upon the `iced-x86` disassembler and block
//! encoder.
//!
//! The target is redirected using a relative `jmp` (5 bytes). If the target is
//! too small, either trailing padding (`nop`/`int3`) or a hot-patch area
//! preceding the function is used. Detours further away than ±2 GiB (x86-64)
//! are reached via a relay, an absolute jump allocated near the target.
//!
//! Branches within the replaced instructions are relocated along with them. The
//! function is scanned for other branches into them, which are rejected.

use super::{Redirect, Site};
use crate::error::{Error, Result};
use crate::memory::{self, CodeBlock};
use iced_x86::{
  BlockEncoder, BlockEncoderOptions, Code, Decoder, DecoderOptions, FlowControl, Instruction,
  InstructionBlock, Mnemonic, OpKind,
};
use core::ops::Range;
use alloc::vec::Vec;
use alloc::vec;
use core::slice;

#[cfg(target_arch = "x86")]
const BITNESS: u32 = 32;
#[cfg(target_arch = "x86_64")]
const BITNESS: u32 = 64;

/// The maximum distance of generated code from its target.
///
/// Slightly less than 2 GiB, so any branch between the target's prolog and
/// its generated code is guaranteed to be within reach of a `rel32`.
#[cfg(target_arch = "x86_64")]
const MAX_DISTANCE: usize = 0x7FF0_0000;
/// All addresses are reachable using a `rel32`, since displacements wrap.
#[cfg(target_arch = "x86")]
const MAX_DISTANCE: usize = usize::MAX;

/// `jmp rel32`
const JMP_REL32_LEN: usize = 5;
/// `jmp rel8`
const JMP_REL8_LEN: usize = 2;
/// An upper bound for the size of a single relocated instruction.
const MAX_RELOCATED_LEN: usize = 24;

/// How a target is patched.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
  /// Whether the jump resides in the hot-patch area preceding the target.
  hot_patch: bool,
}

/// Prepares the site of `target`, and redirects it to `detour`.
///
/// # Safety
///
/// `target` must point to executable code.
pub(crate) unsafe fn build(target: *const (), detour: *const ()) -> Result<(Site, Redirect)> {
  let target = target as usize;
  let prolog = Prolog::decode(target, JMP_REL32_LEN)?;

  // Determine the area to patch with a jump to the detour
  let hot_patch =
    if prolog.len >= JMP_REL32_LEN || is_padding(target + prolog.len, JMP_REL32_LEN - prolog.len) {
      false
    } else if prolog.len >= JMP_REL8_LEN
      && is_padding(target.wrapping_sub(JMP_REL32_LEN), JMP_REL32_LEN)
      && memory::is_executable(target.wrapping_sub(JMP_REL32_LEN) as *const ())?
    {
      true
    } else {
      return Err(Error::PatchAreaTooSmall);
    };

  let layout = Layout { hot_patch };
  let (patch_address, patch_len) = layout.patch_area(target);

  // Relocated references to the patched bytes would observe the detour jump
  if prolog.references_memory(patch_address..patch_address + patch_len) {
    return Err(Error::UnsupportedInstruction);
  }

  // The code following the prolog would branch into the midst of the jump
  if prolog.is_branched_into(target, target + 1..patch_address + patch_len) {
    return Err(Error::UnsupportedInstruction);
  }

  let redirect = redirect(patch_address as *mut u8, layout, detour)?;
  // SAFETY: The patch area has been verified to be readable.
  let original = unsafe { slice::from_raw_parts(patch_address as *const u8, patch_len) }.to_vec();
  let (trampoline, relocated) = prolog.relocate(target)?;

  let site = Site {
    patch_address: patch_address as *mut u8,
    original,
    trampoline,
    relocated,
    layout,
  };
  Ok((site, redirect))
}

/// Redirects the site patched at `patch_address` to `detour`.
pub(crate) fn redirect(patch_address: *mut u8, layout: Layout, detour: *const ()) -> Result<Redirect> {
  let (patch_address, detour) = (patch_address as usize, detour as usize);

  // A relay is required if the detour is out of reach for a `rel32`
  let jump_end = patch_address + JMP_REL32_LEN;
  let relay = if rel32(jump_end, detour).is_some() {
    None
  } else {
    let code = absolute_jump(detour);
    let mut relay = memory::allocate_near(patch_address, MAX_DISTANCE, code.len())?;
    // SAFETY: The relay has just been allocated, and cannot be executing.
    unsafe { relay.write(&code)? };
    Some(relay)
  };

  let destination = relay.as_ref().map_or(detour, CodeBlock::address);
  let displacement = rel32(jump_end, destination).ok_or(Error::NoNearbyMemory)?;

  let mut patched = Vec::with_capacity(JMP_REL32_LEN + JMP_REL8_LEN);
  patched.push(0xE9);
  patched.extend_from_slice(&displacement.to_le_bytes());
  if layout.hot_patch {
    // A short jump from the target to the hot-patch area preceding it
    patched.extend_from_slice(&[0xEB, (-((JMP_REL32_LEN + JMP_REL8_LEN) as i8)) as u8]);
  }

  Ok(Redirect { patched, relay })
}

/// Returns a stub jumping to the address stored at `pointer`.
///
/// No register is clobbered, since the target need not be the entry of a
/// function (see [`RawDetour::new`]). On x86-64, the stub is therefore
/// allocated within reach of `pointer`, which it jumps through using a
/// RIP-relative operand. Otherwise, it is allocated near `origin`.
///
/// It begins with a landing pad, since it is called indirectly (a `nop` unless
/// indirect branch tracking is enforced).
///
/// # Safety
///
/// The caller must hold the global patch lock.
///
/// [`RawDetour::new`]: crate::RawDetour::new
pub(crate) unsafe fn link(pointer: *const usize, origin: usize) -> Result<CodeBlock> {
  #[cfg(target_arch = "x86_64")]
  let (code, mut stub) = {
    // endbr64; jmp qword ptr [rip + disp32]
    const LEN: usize = 10;
    let _ = origin;
    let stub = memory::allocate_near(pointer as usize, MAX_DISTANCE, LEN)?;
    let displacement = rel32(stub.address() + LEN, pointer as usize).ok_or(Error::NoNearbyMemory)?;
    let mut code = vec![0xF3, 0x0F, 0x1E, 0xFA, 0xFF, 0x25];
    code.extend_from_slice(&displacement.to_le_bytes());
    (code, stub)
  };
  #[cfg(target_arch = "x86")]
  let (code, mut stub) = {
    // endbr32; jmp dword ptr [abs32]
    let mut code = vec![0xF3, 0x0F, 0x1E, 0xFB, 0xFF, 0x25];
    code.extend_from_slice(&(pointer as u32).to_le_bytes());
    let stub = memory::allocate_near(origin, usize::MAX, code.len())?;
    (code, stub)
  };
  // SAFETY: The stub has just been allocated, and cannot be executing.
  unsafe { stub.write(&code)? };
  Ok(stub)
}

impl Layout {
  /// Returns the address and length of the patched bytes of `target`.
  fn patch_area(self, target: usize) -> (usize, usize) {
    if self.hot_patch {
      (target - JMP_REL32_LEN, JMP_REL32_LEN + JMP_REL8_LEN)
    } else {
      (target, JMP_REL32_LEN)
    }
  }
}

/// The instructions of a target that are replaced by the detour jump.
struct Prolog {
  instructions: Vec<Instruction>,
  /// The number of bytes spanned by the instructions.
  len: usize,
  /// The number of readable bytes at the target (at most `SCAN_LEN`).
  available: usize,
  /// Whether the target returns, or unconditionally leaves, within the prolog.
  terminated: bool,
}

impl Prolog {
  /// The number of bytes inspected for branches into the patched bytes.
  const SCAN_LEN: usize = 1024;

  /// Decodes instructions at `target` until at least `margin` bytes are
  /// covered, or the function unconditionally terminates.
  fn decode(target: usize, margin: usize) -> Result<Self> {
    let available = memory::readable_len(target, Self::SCAN_LEN);
    // SAFETY: The range has been verified to be readable.
    let bytes = unsafe { slice::from_raw_parts(target as *const u8, available) };
    let mut decoder = Decoder::with_ip(BITNESS, bytes, target as u64, DecoderOptions::NONE);

    let margin_range = target as u64..(target + margin) as u64;
    // The furthest destination of a branch internal to the prolog
    let mut branch_end = target as u64;
    let mut instructions = Vec::new();
    let mut terminated = false;

    while decoder.position() < margin && !terminated {
      if !decoder.can_decode() {
        return Err(Error::InvalidInstruction);
      }

      let instruction = decoder.decode();
      if instruction.is_invalid() {
        return Err(Error::InvalidInstruction);
      }

      // Instructions preceding the destination of an internal branch are
      // conditionally executed, so the function has not yet terminated.
      let in_branch = instruction.ip() < branch_end;

      match instruction.flow_control() {
        FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch => {
          let destination = near_branch_target(&instruction);
          match destination {
            Some(destination) if margin_range.contains(&destination) => {
              branch_end = branch_end.max(destination);
            },
            _ if instruction.flow_control() == FlowControl::UnconditionalBranch => {
              terminated = !in_branch;
            },
            _ => {},
          }
        },
        FlowControl::Return | FlowControl::IndirectBranch => terminated = !in_branch,
        #[cfg(target_arch = "x86")]
        FlowControl::Call if instruction.code() == Code::Call_rel32_32 => {
          // Position-independent i686 code retrieves its own address using a
          // call (e.g. `call __x86.get_pc_thunk.bx`). The return address must
          // therefore refer to the original code, not the trampoline. Since a
          // `call rel32` is five bytes, the return address is always past the
          // patched area.
          let mut push = Instruction::with1(Code::Pushd_imm32, instruction.next_ip32())
            .map_err(|_| Error::UnsupportedInstruction)?;
          push.set_ip(instruction.ip());
          let jump = Instruction::with_branch(Code::Jmp_rel32_32, instruction.near_branch_target())
            .map_err(|_| Error::UnsupportedInstruction)?;

          instructions.extend([push, jump]);
          terminated = true;
          continue;
        },
        _ => {},
      }

      instructions.push(instruction);
    }

    let len = decoder.position();

    // Internal branches must target instruction boundaries, so they can be
    // relocated along with their destination.
    let prolog_range = target as u64..(target + len) as u64;
    let is_valid = instructions.iter().all(|instruction| {
      near_branch_target(instruction)
        .filter(|destination| prolog_range.contains(destination))
        .is_none_or(|destination| instructions.iter().any(|other| other.ip() == destination))
    });

    if !is_valid {
      return Err(Error::UnsupportedInstruction);
    }

    Ok(Prolog {
      instructions,
      len,
      available,
      terminated,
    })
  }

  /// Returns whether the code following the prolog of `target` branches to any
  /// address in `range`.
  ///
  /// The end of the function is unknown, so a fixed number of bytes is
  /// inspected, or fewer if they cannot be decoded (e.g. if they are data).
  fn is_branched_into(&self, target: usize, range: Range<usize>) -> bool {
    let address = target + self.len;
    // SAFETY: The range was verified to be readable when it was decoded.
    let bytes = unsafe { slice::from_raw_parts(address as *const u8, self.available - self.len) };
    let range = range.start as u64..range.end as u64;

    Decoder::with_ip(BITNESS, bytes, address as u64, DecoderOptions::NONE)
      .into_iter()
      .take_while(|instruction| !instruction.is_invalid())
      .filter_map(|instruction| near_branch_target(&instruction))
      .any(|destination| range.contains(&destination))
  }

  /// Returns whether any instruction references memory in `range`.
  fn references_memory(&self, range: Range<usize>) -> bool {
    self.instructions.iter().any(|instruction| {
      instruction.is_ip_rel_memory_operand()
        && (range.start as u64..range.end as u64).contains(&instruction.ip_rel_memory_address())
    })
  }

  /// Relocates the prolog to a trampoline allocated close to `target`.
  ///
  /// Returns the trampoline, and the offsets of the relocated instructions
  /// (see [`Site::relocated`]).
  fn relocate(&self, target: usize) -> Result<(CodeBlock, Vec<(u32, u32)>)> {
    let mut instructions = self.instructions.clone();

    if !self.terminated {
      // Resume execution after the prolog in the original function
      let resume = (target + self.len) as u64;
      #[cfg(target_arch = "x86")]
      let code = Code::Jmp_rel32_32;
      #[cfg(target_arch = "x86_64")]
      let code = Code::Jmp_rel32_64;

      // The block encoder redirects branches to addresses of instructions within
      // the block. The jump must therefore not be assigned the address it
      // branches to (its address is irrelevant, and defaults to zero).
      let jump =
        Instruction::with_branch(code, resume).map_err(|_| Error::UnsupportedInstruction)?;
      instructions.push(jump);
    }

    let capacity = self.len + instructions.len() * MAX_RELOCATED_LEN;
    let mut trampoline = memory::allocate_near(target, MAX_DISTANCE, capacity)?;

    // Relative branches and RIP-relative operands are adjusted for their new
    // location, and branches to relocated instructions are redirected.
    let block = InstructionBlock::new(&instructions, trampoline.address() as u64);
    let encoded =
      BlockEncoder::encode(BITNESS, block, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS)
        .map_err(|_| Error::UnsupportedInstruction)?;
    let code = encoded.code_buffer;

    if code.len() > trampoline.len() {
      return Err(Error::UnsupportedInstruction);
    }

    // Generated instructions (e.g. the jump back) have no address in the
    // prolog, and rewritten instructions have no offset (`u32::MAX`).
    let prolog = target as u64..(target + self.len) as u64;
    let relocated = instructions
      .iter()
      .zip(encoded.new_instruction_offsets)
      .filter(|(instruction, offset)| prolog.contains(&instruction.ip()) && *offset != u32::MAX)
      .map(|(instruction, offset)| ((instruction.ip() - target as u64) as u32, offset))
      .collect();

    // SAFETY: The trampoline has just been allocated, and cannot be executing.
    unsafe { trampoline.write(&code)? };
    Ok((trampoline, relocated))
  }
}

/// Returns the destination of a relative branch.
fn near_branch_target(instruction: &Instruction) -> Option<u64> {
  matches!(
    instruction.op0_kind(),
    OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
  )
  .then(|| instruction.near_branch_target())
}

/// Returns whether `len` bytes at `address` consist of code padding only.
fn is_padding(address: usize, len: usize) -> bool {
  // A multi-byte NOP may extend beyond the inspected range
  let available = memory::readable_len(address, len + 15);
  if available < len {
    return false;
  }

  // SAFETY: The range has been verified to be readable.
  let bytes = unsafe { slice::from_raw_parts(address as *const u8, available) };
  if bytes[..len].iter().all(|byte| matches!(byte, 0x90 | 0xCC)) {
    return true;
  }

  let mut decoder = Decoder::with_ip(BITNESS, bytes, address as u64, DecoderOptions::NONE);
  while decoder.position() < len {
    let instruction = decoder.decode();
    if instruction.is_invalid() || !matches!(instruction.mnemonic(), Mnemonic::Nop | Mnemonic::Int3)
    {
      return false;
    }
  }
  true
}

/// Returns the displacement of a relative jump ending at `source`, if
/// `destination` is within reach.
fn rel32(source: usize, destination: usize) -> Option<i32> {
  if cfg!(target_arch = "x86") {
    // Displacements wrap around the 32-bit address space
    Some(destination.wrapping_sub(source) as i32)
  } else {
    i32::try_from((destination as i64).wrapping_sub(source as i64)).ok()
  }
}

/// Returns an absolute, indirect jump (x86-64).
fn absolute_jump(destination: usize) -> Vec<u8> {
  // jmp qword ptr [rip+0]
  let mut code = vec![0xFF, 0x25, 0x00, 0x00, 0x00, 0x00];
  code.extend_from_slice(&(destination as u64).to_le_bytes());
  code
}

#[cfg(all(test, unix))]
#[path = "x86_differential.rs"]
mod differential;
