use std::io::{self, Read, Write};

use crate::snapshot::{invalid, read_bool, read_words, write_words};

use super::{Cpu, Wait};

impl Cpu {
    pub(crate) fn save_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        write_words(
            output,
            &[
                self.pc,
                u64::from(self.nzcv),
                self.wait as u64,
                u64::from(self.timer.is_some()),
            ],
        )?;
        write_words(output, &self.x)?;
        for vector in self.vector {
            write_words(output, &[vector as u64, (vector >> 64) as u64])?;
        }
        self.system.save_snapshot(output)?;
        if let Some(timer) = &self.timer {
            timer.save_snapshot(output)?;
        }
        write_words(output, &[self.executed_instructions, u64::from(self.max_block_size), self.reset_vector])?;
        self.pmu.save(output)?;
        let state = self.system.random_state;
        write_words(output, &[u64::from(state.is_some()), state.unwrap_or(0)])
    }

    pub(crate) fn load_snapshot(&mut self, input: &mut impl Read, version: u8) -> io::Result<()> {
        let [pc, nzcv, wait, timer] = read_words(input)?;
        if nzcv > 15 || read_bool(timer)? != self.timer.is_some() || !pc.is_multiple_of(4) {
            return Err(invalid("invalid AArch64 snapshot CPU configuration"));
        }
        self.pc = pc;
        self.nzcv = nzcv as u8;
        self.wait = match wait {
            0 => Wait::None,
            1 => Wait::Event,
            2 => Wait::Interrupt,
            _ => return Err(invalid("invalid AArch64 snapshot wait state")),
        };
        self.x = read_words(input)?;
        for destination in &mut self.vector {
            let [low, high] = read_words(input)?;
            *destination = u128::from(low) | (u128::from(high) << 64);
        }
        self.system.load_snapshot(input, version)?;
        if let Some(timer) = &mut self.timer {
            timer.load_snapshot(input)?;
        }
        if version >= 3 {
            let [executed, max_block_size] = read_words(input)?;
            self.executed_instructions = executed;
            self.max_block_size = u32::try_from(max_block_size).map_err(io::Error::other)?;
            if self.max_block_size == 0 {
                return Err(invalid("AArch64 maximum block size is zero"));
            }
        } else {
            self.executed_instructions = 0;
            self.max_block_size = 256;
        }
        self.reset_vector = if version >= 4 {
            let [value] = read_words(input)?;
            if !value.is_multiple_of(4) {
                return Err(invalid("unaligned AArch64 reset vector"));
            }
            value
        } else {
            0
        };
        if version >= 5 {
            self.pmu.load(input)?;
        } else {
            self.pmu = super::pmu::Pmu::default();
        }
        if version >= 9 {
            let [enabled, seed] = read_words(input)?;
            self.system.random_state = read_bool(enabled)?.then_some(seed);
        }
        self.block_instructions = 0;
        self.memory_fault = None;
        self.tlb.invalidate();
        Ok(())
    }
}
