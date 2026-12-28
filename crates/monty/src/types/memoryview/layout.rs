//! Physical layout and scalar access for direct byte-buffer views.

use super::MemoryView;
use crate::{
    bytecode::VM,
    exception_private::{ExcType, RunResult, SimpleException},
    resource_checks::check_repeat_size,
    value::Value,
};

impl MemoryView {
    pub(crate) fn checked_len(&self) -> RunResult<usize> {
        self.check_live()?;
        Ok(self.len)
    }

    pub(super) fn is_contiguous(&self) -> bool {
        // CPython requires the item stride for empty views, but ignores singleton strides.
        self.len == 1 || self.step == 1
    }

    pub(crate) fn contiguous<'a>(&self, vm: &'a VM<'_>) -> Result<&'a [u8], SimpleException> {
        self.check_live()?;
        if !self.is_contiguous() {
            return Err(SimpleException::new_msg(
                ExcType::BufferError,
                "memoryview: underlying buffer is not C-contiguous",
            ));
        }
        let source = self.owner.as_buffer(vm).expect("memoryview owns byte storage");
        let start = if self.len == 0 {
            0
        } else {
            usize::try_from(self.start).expect("view offset")
        };
        Ok(&source[start..start + self.len])
    }

    pub(crate) fn to_vec(&self, vm: &VM<'_>) -> RunResult<Vec<u8>> {
        self.check_live()?;
        check_repeat_size(self.len, 1, vm.heap.tracker())?;
        if self.is_contiguous() {
            return Ok(self.contiguous(vm)?.to_vec());
        }
        let source = self.owner.as_buffer(vm).expect("view owner");
        let mut result = Vec::with_capacity(self.len);
        for index in 0..self.len {
            result.push(source[self.offset(index)]);
            vm.heap.tracker().check_time_every(index)?;
        }
        Ok(result)
    }

    pub(super) fn offset(&self, index: usize) -> usize {
        let offset = i128::from(self.start) + i128::try_from(index).expect("view index") * i128::from(self.step);
        usize::try_from(offset).expect("normalized view offset")
    }

    pub(super) fn item(&self, index: usize, vm: &VM<'_>) -> Value {
        let source = self.owner.as_buffer(vm).expect("view owner");
        Value::Int(i64::from(source[self.offset(index)]))
    }
}
