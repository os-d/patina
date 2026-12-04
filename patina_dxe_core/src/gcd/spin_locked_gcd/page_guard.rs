//! Shared page-guard reservations and original-extent lifetime tracking.

use super::{
    AllocateType, EfiError, GCD, GcdMemoryType, MemoryBlock, MemoryStateTransition, SpinLockedGcd, UEFI_PAGE_SIZE,
    align_up, efi, ensure, error,
};
use crate::gcd::MemoryProtectionPolicy;
use crate::gcd::memory_block::GuardExtent;

pub(super) struct GuardedAllocation {
    pub(super) base: usize,
    pub(super) new_guards: [Option<usize>; 2],
}

impl GCD {
    #[cfg(test)]
    pub(super) fn allocate_guarded_memory_space(
        &mut self,
        allocate_type: AllocateType,
        alignment: usize,
        len: usize,
        image_handle: efi::Handle,
        device_handle: Option<efi::Handle>,
    ) -> Result<usize, EfiError> {
        self.allocate_guarded_memory_space_with_policy(
            allocate_type,
            alignment,
            len,
            image_handle,
            device_handle,
            &MemoryProtectionPolicy::new(),
        )
        .map(|allocation| allocation.base)
    }

    pub(super) fn allocate_guarded_memory_space_with_policy(
        &mut self,
        allocate_type: AllocateType,
        alignment: usize,
        len: usize,
        image_handle: efi::Handle,
        device_handle: Option<efi::Handle>,
        policy: &MemoryProtectionPolicy,
    ) -> Result<GuardedAllocation, EfiError> {
        ensure!(self.is_ready(), EfiError::NotReady);
        ensure!(!self.memory_space_locked, EfiError::AccessDenied);
        ensure!(len != 0 && len.is_multiple_of(UEFI_PAGE_SIZE) && !image_handle.is_null(), EfiError::InvalidParameter);
        let alignment = 1usize
            .checked_shl(alignment as u32)
            .filter(|_| alignment < usize::BITS as usize)
            .ok_or(EfiError::InvalidParameter)?
            .max(UEFI_PAGE_SIZE);
        if let AllocateType::Address(address) = allocate_type {
            ensure!(address.is_multiple_of(alignment), EfiError::InvalidParameter);
        }
        ensure!(self.memory_blocks.capacity() - self.memory_blocks.len() >= 6, EfiError::OutOfResources);

        if self.prioritize_32_bit_memory
            && matches!(allocate_type, AllocateType::TopDown(None))
            && let Ok(allocation) = self.allocate_guarded_memory_space_with_policy(
                AllocateType::TopDown(Some(u32::MAX as usize)),
                alignment.trailing_zeros() as usize,
                len,
                image_handle,
                device_handle,
                policy,
            )
        {
            return Ok(allocation);
        }

        let top_down = matches!(allocate_type, AllocateType::TopDown(_));
        let maximum = match allocate_type {
            AllocateType::BottomUp(maximum) | AllocateType::TopDown(maximum) => maximum.unwrap_or(usize::MAX),
            AllocateType::Address(_) => usize::MAX,
        };
        let mut current = if top_down { self.memory_blocks.last_idx() } else { self.memory_blocks.first_idx() };
        while let Some(index) = current {
            let block = *self.memory_blocks.get_with_idx(index).expect("index came from the memory tree");
            current = if top_down { self.memory_blocks.prev_idx(index) } else { self.memory_blocks.next_idx(index) };
            let respect_ownership = !matches!(allocate_type, AllocateType::Address(_));
            if block.as_ref().memory_type != GcdMemoryType::SystemMemory
                || !block.can_allocate(image_handle, respect_ownership)
            {
                continue;
            }
            let end = block.end().min(maximum.saturating_add(1));
            let head_shared = self.memory_blocks.prev_idx(index)
                .and_then(|previous| self.memory_blocks.get_with_idx(previous))
                .is_some_and(|previous| matches!(previous, MemoryBlock::Guard(descriptor, owners)
                    if previous.end() == block.start() && owners.right == 0
                        && descriptor.image_handle == image_handle && descriptor.device_handle == device_handle.unwrap_or(block.as_ref().device_handle)));
            let tail_shared = self.memory_blocks.next_idx(index)
                .and_then(|next| self.memory_blocks.get_with_idx(next))
                .is_some_and(|next| matches!(next, MemoryBlock::Guard(descriptor, owners)
                    if next.start() == block.end() && owners.left == 0
                        && descriptor.image_handle == image_handle && descriptor.device_handle == device_handle.unwrap_or(block.as_ref().device_handle)
                        && next.end().saturating_sub(1) <= maximum));
            let address = match allocate_type {
                AllocateType::Address(address) => address,
                AllocateType::BottomUp(_) => {
                    let Some(start) = block.start().checked_add(if head_shared { 0 } else { UEFI_PAGE_SIZE }) else {
                        continue;
                    };
                    let Ok(address) = align_up(start, alignment) else { continue };
                    address
                }
                AllocateType::TopDown(_) => {
                    let Some(address) = end
                        .checked_sub(if tail_shared && end == block.end() { 0 } else { UEFI_PAGE_SIZE })
                        .and_then(|end| end.checked_sub(len))
                    else {
                        continue;
                    };
                    address & !(alignment - 1)
                }
            };
            let Some(start) = address.checked_sub(UEFI_PAGE_SIZE) else { continue };
            let Some(payload_end) = address.checked_add(len) else { continue };
            let Some(reservation_end) = payload_end.checked_add(UEFI_PAGE_SIZE) else { continue };
            let reuse_head = head_shared && address == block.start();
            let reuse_tail = tail_shared && payload_end == block.end();
            let reserved_start = if reuse_head { address } else { start };
            let reserved_end = if reuse_tail { payload_end } else { reservation_end };
            if reserved_start < block.start() || reserved_end > end || reservation_end.saturating_sub(1) > maximum {
                continue;
            }
            let extent = GuardExtent { start: address, end: payload_end };
            let attributes =
                policy.apply_allocated_memory_protection_policy(block.as_ref().attributes, GcdMemoryType::SystemMemory);
            Self::split_state_transition_at_idx(
                &mut self.memory_blocks,
                index,
                reserved_start,
                reserved_end - reserved_start,
                if respect_ownership {
                    MemoryStateTransition::AllocateRespectingOwnership(image_handle, device_handle)
                } else {
                    MemoryStateTransition::Allocate(image_handle, device_handle)
                },
            )?;
            for (base, size, transition) in [
                (start, UEFI_PAGE_SIZE, MemoryStateTransition::MakeGuard(extent)),
                (address, len, MemoryStateTransition::SetAttributes(attributes)),
                (address, len, MemoryStateTransition::MarkGuarded(extent)),
                (payload_end, UEFI_PAGE_SIZE, MemoryStateTransition::MakeGuard(extent)),
            ] {
                let index = self.memory_blocks.get_closest_idx(&(base as u64)).expect("reserved range exists");
                Self::split_state_transition_at_idx(&mut self.memory_blocks, index, base, size, transition)?;
            }
            return Ok(GuardedAllocation {
                base: address,
                new_guards: [(!reuse_head).then_some(start), (!reuse_tail).then_some(payload_end)],
            });
        }
        Err(
            if matches!(
                allocate_type,
                AllocateType::Address(_) | AllocateType::BottomUp(Some(_)) | AllocateType::TopDown(Some(_))
            ) {
                EfiError::NotFound
            } else {
                EfiError::OutOfResources
            },
        )
    }

    pub(super) fn release_unused_guards(
        &mut self,
        extent: GuardExtent,
        preserve_ownership: bool,
    ) -> Result<(), EfiError> {
        let mut payload = self.memory_blocks.get_closest_idx(&(extent.start as u64));
        while let Some(index) = payload {
            let candidate = self.memory_blocks.get_with_idx(index).expect("index came from the memory tree");
            if candidate.start() >= extent.end {
                break;
            }
            if matches!(candidate, MemoryBlock::Guarded(_, owner) if *owner == extent) {
                return Ok(());
            }
            payload = self.memory_blocks.next_idx(index);
        }
        for start in [extent.start - UEFI_PAGE_SIZE, extent.end] {
            let index = self.memory_blocks.get_closest_idx(&(start as u64)).ok_or(EfiError::NotFound)?;
            ensure!(
                matches!(self.memory_blocks.get_with_idx(index), Some(MemoryBlock::Guard(_, owners))
                    if (start < extent.start && owners.right == extent.start) || (start == extent.end && owners.left == extent.start)),
                EfiError::NotFound
            );
            Self::split_state_transition_at_idx(
                &mut self.memory_blocks,
                index,
                start,
                UEFI_PAGE_SIZE,
                MemoryStateTransition::ReleaseGuard(extent),
            )?;
            let index = self.memory_blocks.get_closest_idx(&(start as u64)).expect("released guard exists");
            if matches!(self.memory_blocks.get_with_idx(index), Some(MemoryBlock::Guard(..))) {
                continue;
            }
            let transition = if preserve_ownership {
                MemoryStateTransition::FreePreservingOwnership
            } else {
                MemoryStateTransition::Free
            };
            Self::split_state_transition_at_idx(&mut self.memory_blocks, index, start, UEFI_PAGE_SIZE, transition)?;
        }
        Ok(())
    }
}

impl SpinLockedGcd {
    #[cfg(any(test, feature = "compatibility_mode_allowed"))]
    pub(crate) fn is_guard_page(&self, address: usize) -> Result<bool, EfiError> {
        let memory = self.memory.checked_lock()?;
        Ok(memory
            .memory_blocks
            .get_closest_idx(&(address as u64))
            .and_then(|index| memory.memory_blocks.get_with_idx(index))
            .is_some_and(|block| address < block.end() && matches!(block, MemoryBlock::Guard(..))))
    }
}
