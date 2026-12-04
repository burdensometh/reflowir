use std::collections::BTreeMap;
use std::fmt;

use crate::ir::{BinaryOp, BlockId, Function, Opcode, Terminator, Type, ValueId};

use super::{Address, EventKind, FaultAction, FaultPlan, FaultPoint, Memory, MemoryError, Trace};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionOptions {
    pub fuel: u64,
    pub memory_cells: u32,
    pub trace_definitions: bool,
    pub faults: FaultPlan,
}
impl Default for ExecutionOptions {
    fn default() -> Self {
        Self {
            fuel: 100_000,
            memory_cells: 16_384,
            trace_definitions: false,
            faults: FaultPlan::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionError {
    Arity {
        expected: usize,
        actual: usize,
    },
    MissingBlock(BlockId),
    MissingValue(ValueId),
    InvalidBoolean(i64),
    DivisionByZero,
    ArithmeticOverflow,
    InvalidShift(i64),
    Memory(MemoryError),
    Assertion(i64),
    Trap(i64),
    OutOfFuel,
    Host(String),
    Injected(String),
    MissingPhiInput {
        block: BlockId,
        predecessor: BlockId,
    },
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
impl std::error::Error for ExecutionError {}

pub trait Host {
    fn call(&mut self, name: &str, arguments: &[i64]) -> Result<i64, String>;
}

#[derive(Clone, Debug, Default)]
pub struct StandardHost {
    pub calls: Vec<(String, Vec<i64>)>,
}
impl Host for StandardHost {
    fn call(&mut self, name: &str, arguments: &[i64]) -> Result<i64, String> {
        self.calls.push((name.to_string(), arguments.to_vec()));
        match name {
            "identity" => arguments
                .first()
                .copied()
                .ok_or_else(|| "identity needs one argument".into()),
            "sum" => arguments.iter().try_fold(0i64, |total, value| {
                total
                    .checked_add(*value)
                    .ok_or_else(|| "sum overflow".into())
            }),
            "max" => arguments
                .iter()
                .copied()
                .max()
                .ok_or_else(|| "max needs arguments".into()),
            "min" => arguments
                .iter()
                .copied()
                .min()
                .ok_or_else(|| "min needs arguments".into()),
            _ => Err(format!("unknown host function `{name}`")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionResult {
    pub returned: Option<i64>,
    pub printed: Vec<i64>,
    pub memory: Vec<(Address, i64)>,
    pub trace: Trace,
    pub steps: u64,
    pub visited: BTreeMap<BlockId, u64>,
}

pub fn execute(
    function: &Function,
    arguments: &[i64],
    options: &ExecutionOptions,
    host: &mut dyn Host,
) -> Result<ExecutionResult, ExecutionError> {
    if arguments.len() != function.parameters.len() {
        return Err(ExecutionError::Arity {
            expected: function.parameters.len(),
            actual: arguments.len(),
        });
    }
    let mut values = BTreeMap::<ValueId, i64>::new();
    for (parameter, value) in function.parameters.iter().zip(arguments) {
        values.insert(parameter.value, *value);
    }
    let mut memory = Memory::new(options.memory_cells);
    let mut printed = Vec::new();
    let mut trace = Trace::default();
    let mut visited = BTreeMap::<BlockId, u64>::new();
    let mut current = function.entry;
    let mut predecessor = None;
    let mut steps = 0u64;
    let mut loads = 0u64;
    let mut stores = 0u64;
    let mut calls = 0u64;
    loop {
        if steps >= options.fuel {
            return Err(ExecutionError::OutOfFuel);
        }
        let block = function
            .block(current)
            .ok_or(ExecutionError::MissingBlock(current))?;
        *visited.entry(current).or_default() += 1;
        trace.push(steps, EventKind::EnterBlock(current));
        // Phi assignments are parallel: every right-hand side reads the incoming
        // environment before any phi result is written.
        let mut phi_values = Vec::new();
        for phi in &block.phis {
            let incoming = phi
                .incoming
                .iter()
                .find(|incoming| Some(incoming.predecessor) == predecessor)
                .ok_or(ExecutionError::MissingPhiInput {
                    block: current,
                    predecessor: predecessor.unwrap_or(current),
                })?;
            phi_values.push((phi.result, read(&values, incoming.value)?));
        }
        for (result, value) in phi_values {
            values.insert(result, value);
            if options.trace_definitions {
                trace.push(steps, EventKind::Define(result, value));
            }
        }
        for instruction in &block.instructions {
            steps = steps.checked_add(1).ok_or(ExecutionError::OutOfFuel)?;
            if steps > options.fuel {
                return Err(ExecutionError::OutOfFuel);
            }
            apply_fault(options.faults.action(&FaultPoint::Step(steps)))?;
            let ordinal_fault = match &instruction.opcode {
                Opcode::Load { .. } => {
                    loads += 1;
                    options.faults.action(&FaultPoint::LoadNumber(loads))
                }
                Opcode::Store { .. } => {
                    stores += 1;
                    options.faults.action(&FaultPoint::StoreNumber(stores))
                }
                Opcode::Call { .. } => {
                    calls += 1;
                    options.faults.action(&FaultPoint::CallNumber(calls))
                }
                _ => None,
            };
            let replacement = replacement_fault(ordinal_fault)?;
            let result = if let Some(value) = replacement {
                Some(value)
            } else {
                eval_opcode(
                    &instruction.opcode,
                    &values,
                    &mut memory,
                    &mut printed,
                    &mut trace,
                    steps,
                    host,
                )?
            };
            if let (Some(id), Some(value)) = (instruction.result, result) {
                values.insert(id, value);
                if options.trace_definitions {
                    trace.push(steps, EventKind::Define(id, value));
                }
            }
        }
        steps += 1;
        match &block.terminator {
            Terminator::Jump(target) => {
                predecessor = Some(current);
                current = *target;
            }
            Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => {
                let value = read(&values, *condition)?;
                if value != 0 && value != 1 {
                    return Err(ExecutionError::InvalidBoolean(value));
                }
                predecessor = Some(current);
                current = if value == 1 { *then_block } else { *else_block };
            }
            Terminator::Return(value) => {
                let returned = value.map(|value| read(&values, value)).transpose()?;
                trace.push(steps, EventKind::Return(returned));
                return Ok(ExecutionResult {
                    returned,
                    printed,
                    memory: memory.snapshot(),
                    trace,
                    steps,
                    visited,
                });
            }
            Terminator::Trap(code) => {
                trace.push(steps, EventKind::Trap(*code));
                return Err(ExecutionError::Trap(*code));
            }
        }
    }
}

fn apply_fault(action: Option<&FaultAction>) -> Result<(), ExecutionError> {
    match action {
        None | Some(FaultAction::ReplaceValue(_)) => Ok(()),
        Some(FaultAction::Trap(code)) => Err(ExecutionError::Trap(*code)),
        Some(FaultAction::Fail(message)) => Err(ExecutionError::Injected(message.clone())),
    }
}

fn replacement_fault(action: Option<&FaultAction>) -> Result<Option<i64>, ExecutionError> {
    apply_fault(action)?;
    Ok(match action {
        Some(FaultAction::ReplaceValue(value)) => Some(*value),
        _ => None,
    })
}

fn eval_opcode(
    opcode: &Opcode,
    values: &BTreeMap<ValueId, i64>,
    memory: &mut Memory,
    printed: &mut Vec<i64>,
    trace: &mut Trace,
    step: u64,
    host: &mut dyn Host,
) -> Result<Option<i64>, ExecutionError> {
    Ok(match opcode {
        Opcode::Const(value) => Some(*value),
        Opcode::Binary { op, lhs, rhs } => {
            Some(eval_binary(op, read(values, *lhs)?, read(values, *rhs)?)?)
        }
        Opcode::Copy(value) => Some(read(values, *value)?),
        Opcode::Select {
            condition,
            when_true,
            when_false,
        } => {
            let condition = read(values, *condition)?;
            if condition != 0 && condition != 1 {
                return Err(ExecutionError::InvalidBoolean(condition));
            }
            Some(read(
                values,
                if condition == 1 {
                    *when_true
                } else {
                    *when_false
                },
            )?)
        }
        Opcode::Alloc { cells } => Some(memory.allocate(*cells).map_err(ExecutionError::Memory)?.0),
        Opcode::Load { address, .. } => {
            let address = Address(read(values, *address)?);
            let value = memory.load(address).map_err(ExecutionError::Memory)?;
            trace.push(step, EventKind::Load(address.0, value));
            Some(value)
        }
        Opcode::Store { address, value, .. } => {
            let address = Address(read(values, *address)?);
            let value = read(values, *value)?;
            memory
                .store(address, value)
                .map_err(ExecutionError::Memory)?;
            trace.push(step, EventKind::Store(address.0, value));
            None
        }
        Opcode::Call {
            function,
            arguments,
            ..
        } => {
            let arguments = arguments
                .iter()
                .map(|value| read(values, *value))
                .collect::<Result<Vec<_>, _>>()?;
            let result = host
                .call(function, &arguments)
                .map_err(ExecutionError::Host)?;
            trace.push(step, EventKind::Call(function.clone(), arguments, result));
            Some(result)
        }
        Opcode::Print(value) => {
            let value = read(values, *value)?;
            printed.push(value);
            trace.push(step, EventKind::Print(value));
            None
        }
        Opcode::Assert { condition, code } => {
            if read(values, *condition)? != 1 {
                return Err(ExecutionError::Assertion(*code));
            }
            None
        }
    })
}

fn read(values: &BTreeMap<ValueId, i64>, value: ValueId) -> Result<i64, ExecutionError> {
    values
        .get(&value)
        .copied()
        .ok_or(ExecutionError::MissingValue(value))
}

fn eval_binary(op: &BinaryOp, left: i64, right: i64) -> Result<i64, ExecutionError> {
    let boolean = |value: bool| if value { 1 } else { 0 };
    match op {
        BinaryOp::Add => left
            .checked_add(right)
            .ok_or(ExecutionError::ArithmeticOverflow),
        BinaryOp::Sub => left
            .checked_sub(right)
            .ok_or(ExecutionError::ArithmeticOverflow),
        BinaryOp::Mul => left
            .checked_mul(right)
            .ok_or(ExecutionError::ArithmeticOverflow),
        BinaryOp::Div => {
            if right == 0 {
                Err(ExecutionError::DivisionByZero)
            } else {
                left.checked_div(right)
                    .ok_or(ExecutionError::ArithmeticOverflow)
            }
        }
        BinaryOp::Rem => {
            if right == 0 {
                Err(ExecutionError::DivisionByZero)
            } else {
                left.checked_rem(right)
                    .ok_or(ExecutionError::ArithmeticOverflow)
            }
        }
        BinaryOp::Eq => Ok(boolean(left == right)),
        BinaryOp::Ne => Ok(boolean(left != right)),
        BinaryOp::Lt => Ok(boolean(left < right)),
        BinaryOp::Le => Ok(boolean(left <= right)),
        BinaryOp::Gt => Ok(boolean(left > right)),
        BinaryOp::Ge => Ok(boolean(left >= right)),
        BinaryOp::And => Ok(left & right),
        BinaryOp::Or => Ok(left | right),
        BinaryOp::Xor => Ok(left ^ right),
        BinaryOp::Shl | BinaryOp::Shr if !(0..64).contains(&right) => {
            Err(ExecutionError::InvalidShift(right))
        }
        BinaryOp::Shl => left
            .checked_shl(right as u32)
            .ok_or(ExecutionError::ArithmeticOverflow),
        BinaryOp::Shr => left
            .checked_shr(right as u32)
            .ok_or(ExecutionError::ArithmeticOverflow),
    }
}

#[allow(dead_code)]
fn _type_marker(_: Type) {}
