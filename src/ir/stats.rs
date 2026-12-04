use std::collections::BTreeMap;

use super::{Effect, Function, Opcode, Program};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionStats {
    pub blocks: usize,
    pub edges: usize,
    pub parameters: usize,
    pub phis: usize,
    pub instructions: usize,
    pub definitions: usize,
    pub uses: usize,
    pub effects: BTreeMap<Effect, usize>,
    pub trapping_instructions: usize,
    pub loads: usize,
    pub stores: usize,
    pub calls: usize,
}

impl FunctionStats {
    pub fn collect(function: &Function) -> Self {
        let mut stats = Self {
            blocks: function.blocks.len(),
            parameters: function.parameters.len(),
            definitions: function.parameters.len(),
            ..Self::default()
        };
        for block in &function.blocks {
            stats.edges += block.successors().len();
            stats.phis += block.phis.len();
            stats.definitions += block.phis.len();
            stats.uses += block
                .phis
                .iter()
                .map(|phi| phi.incoming.len())
                .sum::<usize>();
            stats.uses += block.terminator.operands().len();
            for instruction in &block.instructions {
                stats.instructions += 1;
                stats.definitions += usize::from(instruction.result.is_some());
                stats.uses += instruction.opcode.operands().len();
                *stats
                    .effects
                    .entry(instruction.opcode.effect())
                    .or_default() += 1;
                stats.trapping_instructions += usize::from(instruction.opcode.can_trap());
                match &instruction.opcode {
                    Opcode::Load { .. } => stats.loads += 1,
                    Opcode::Store { .. } => stats.stores += 1,
                    Opcode::Call { .. } => stats.calls += 1,
                    _ => {}
                }
            }
        }
        stats
    }

    pub fn is_straight_line(&self) -> bool {
        self.blocks == 1 && self.edges == 0 && self.phis == 0
    }

    pub fn side_effecting_instructions(&self) -> usize {
        self.effects
            .iter()
            .filter(|(effect, _)| **effect != Effect::Pure)
            .map(|(_, count)| *count)
            .sum()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramStats {
    pub functions: BTreeMap<String, FunctionStats>,
    pub total_blocks: usize,
    pub total_instructions: usize,
    pub total_edges: usize,
}

impl ProgramStats {
    pub fn collect(program: &Program) -> Self {
        let mut result = Self::default();
        for function in &program.functions {
            let stats = FunctionStats::collect(function);
            result.total_blocks += stats.blocks;
            result.total_instructions += stats.instructions;
            result.total_edges += stats.edges;
            result.functions.insert(function.name.clone(), stats);
        }
        result
    }
}
