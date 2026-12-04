use std::collections::{BTreeMap, BTreeSet};

use super::{
    Block, BlockId, Function, Instruction, IntegerRule, Parameter, Phi, PhiIncoming, Program,
    SourceSpan, Terminator, Type, ValueId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    DuplicateBlock(BlockId),
    UnknownBlock(BlockId),
    BlockAlreadyTerminated(BlockId),
    NoCurrentBlock,
    EntryNotDefined(BlockId),
    DuplicateValue(ValueId),
}

pub struct ProgramBuilder {
    program: Program,
}

impl ProgramBuilder {
    pub fn new() -> Self {
        Self {
            program: Program::default(),
        }
    }

    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.program.metadata.insert(key.into(), value.into());
        self
    }

    pub fn push_function(&mut self, function: Function) {
        self.program.functions.push(function);
    }

    pub fn finish(self) -> Program {
        self.program
    }
}

impl Default for ProgramBuilder {
    fn default() -> Self {
        Self::new()
    }
}

struct PendingBlock {
    id: BlockId,
    name: String,
    phis: Vec<Phi>,
    instructions: Vec<Instruction>,
    terminator: Option<Terminator>,
    span: SourceSpan,
}

pub struct FunctionBuilder {
    name: String,
    parameters: Vec<Parameter>,
    return_type: Type,
    integer_rule: IntegerRule,
    entry: BlockId,
    blocks: BTreeMap<BlockId, PendingBlock>,
    order: Vec<BlockId>,
    current: Option<BlockId>,
    values: BTreeSet<ValueId>,
    next_value: u32,
    next_block: u32,
}

impl FunctionBuilder {
    pub fn new(name: impl Into<String>, entry: BlockId) -> Self {
        Self {
            name: name.into(),
            parameters: Vec::new(),
            return_type: Type::I64,
            integer_rule: IntegerRule::default(),
            entry,
            blocks: BTreeMap::new(),
            order: Vec::new(),
            current: None,
            values: BTreeSet::new(),
            next_value: 0,
            next_block: entry.0.saturating_add(1),
        }
    }

    pub fn return_type(&mut self, ty: Type) -> &mut Self {
        self.return_type = ty;
        self
    }

    /// Sets the function's integer arithmetic contract.  The default is
    /// [`IntegerRule::Strict`], matching files that omit the rule.
    pub fn integer_rule(&mut self, rule: IntegerRule) -> &mut Self {
        self.integer_rule = rule;
        self
    }

    pub fn parameter(&mut self, value: ValueId, ty: Type) -> Result<&mut Self, BuildError> {
        if !self.values.insert(value) {
            return Err(BuildError::DuplicateValue(value));
        }
        self.next_value = self.next_value.max(value.0.saturating_add(1));
        self.parameters.push(Parameter {
            value,
            ty,
            name: None,
        });
        Ok(self)
    }

    pub fn fresh_value(&mut self) -> ValueId {
        while self.values.contains(&ValueId(self.next_value)) {
            self.next_value += 1;
        }
        let value = ValueId(self.next_value);
        self.next_value += 1;
        self.values.insert(value);
        value
    }

    pub fn fresh_block(&mut self, name: impl Into<String>) -> Result<BlockId, BuildError> {
        while self.blocks.contains_key(&BlockId(self.next_block)) {
            self.next_block += 1;
        }
        let id = BlockId(self.next_block);
        self.next_block += 1;
        self.create_block(id, name)?;
        Ok(id)
    }

    pub fn create_block(
        &mut self,
        id: BlockId,
        name: impl Into<String>,
    ) -> Result<&mut Self, BuildError> {
        if self.blocks.contains_key(&id) {
            return Err(BuildError::DuplicateBlock(id));
        }
        self.next_block = self.next_block.max(id.0.saturating_add(1));
        self.blocks.insert(
            id,
            PendingBlock {
                id,
                name: name.into(),
                phis: Vec::new(),
                instructions: Vec::new(),
                terminator: None,
                span: SourceSpan::UNKNOWN,
            },
        );
        self.order.push(id);
        self.current = Some(id);
        Ok(self)
    }

    pub fn switch_to(&mut self, id: BlockId) -> Result<&mut Self, BuildError> {
        if !self.blocks.contains_key(&id) {
            return Err(BuildError::UnknownBlock(id));
        }
        self.current = Some(id);
        Ok(self)
    }

    pub fn push_phi(
        &mut self,
        result: ValueId,
        ty: Type,
        incoming: Vec<(BlockId, ValueId)>,
    ) -> Result<&mut Self, BuildError> {
        if !self.values.insert(result) {
            return Err(BuildError::DuplicateValue(result));
        }
        self.next_value = self.next_value.max(result.0.saturating_add(1));
        let block = self.current_block_mut()?;
        block.phis.push(Phi {
            result,
            ty,
            incoming: incoming
                .into_iter()
                .map(|(predecessor, value)| PhiIncoming { predecessor, value })
                .collect(),
            span: SourceSpan::UNKNOWN,
        });
        Ok(self)
    }

    pub fn push_instruction(&mut self, instruction: Instruction) -> Result<&mut Self, BuildError> {
        if let Some(result) = instruction.result {
            if !self.values.insert(result) {
                return Err(BuildError::DuplicateValue(result));
            }
            self.next_value = self.next_value.max(result.0.saturating_add(1));
        }
        let block = self.current_block_mut()?;
        if block.terminator.is_some() {
            return Err(BuildError::BlockAlreadyTerminated(block.id));
        }
        block.instructions.push(instruction);
        Ok(self)
    }

    pub fn terminate(&mut self, terminator: Terminator) -> Result<&mut Self, BuildError> {
        let block = self.current_block_mut()?;
        if block.terminator.is_some() {
            return Err(BuildError::BlockAlreadyTerminated(block.id));
        }
        block.terminator = Some(terminator);
        Ok(self)
    }

    pub fn finish(self) -> Result<Function, BuildError> {
        if !self.blocks.contains_key(&self.entry) {
            return Err(BuildError::EntryNotDefined(self.entry));
        }
        let blocks = self
            .order
            .into_iter()
            .map(|id| {
                let pending = self.blocks.get(&id).expect("ordered block exists");
                Block {
                    id: pending.id,
                    name: pending.name.clone(),
                    phis: pending.phis.clone(),
                    instructions: pending.instructions.clone(),
                    terminator: pending
                        .terminator
                        .clone()
                        .unwrap_or(Terminator::Trap(9001)),
                    span: pending.span,
                }
            })
            .collect();
        Ok(Function {
            name: self.name,
            parameters: self.parameters,
            return_type: self.return_type,
            integer_rule: self.integer_rule,
            entry: self.entry,
            blocks,
        })
    }

    fn current_block_mut(&mut self) -> Result<&mut PendingBlock, BuildError> {
        let id = self.current.ok_or(BuildError::NoCurrentBlock)?;
        self.blocks.get_mut(&id).ok_or(BuildError::UnknownBlock(id))
    }
}

