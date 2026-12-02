//! 纯 Rust 轻量无 JIT WebAssembly 1.0 字节码解释器（仅在 `--features wasm-sandbox` 启用）。
//!
//! 安全不变量：
//! - 零 `unsafe`、零 JIT、零外部依赖；
//! - 彻底拒绝任何 Import 段（零宿主文件系统/网络/环境变量/WASI 逃逸）；
//! - 模块解析、LEB128 编解码与指令执行全程 checked 算术与越界拦截；
//! - 严格维护 WASM 1.0 控制流块 arity 与操作数栈回退/平衡语义；
//! - 每条指令严格扣除 fuel，操作数栈、控制栈、局部变量总数与线性内存（含 `memory.grow`）均受硬限约束。

use super::{
    RuleDecision, RuleEvaluationInput, RuleEvaluationOutput, RuleSandboxError, RuleSandboxLimits,
    WASM_PAGE_BYTES,
};

const WASM_MAGIC_AND_VERSION: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
const VALTYPE_I32: u8 = 0x7f;
const BLOCKTYPE_VOID: u8 = 0x40;
const MAX_CONTROL_DEPTH: usize = 256;
const MAX_LOCALS_PER_FUNC: usize = 1024;
const MAX_INSTRUCTIONS_PER_FUNC: usize = 65_536;

#[derive(Debug, Clone)]
struct FuncType {
    param_count: usize,
    result_count: usize,
}

#[derive(Debug, Clone)]
struct MemoryDecl {
    min_pages: u32,
    max_pages: Option<u32>,
}

#[derive(Debug, Clone)]
struct DataSegment {
    offset: usize,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ParsedFuncBody {
    extra_locals: usize,
    code: Vec<u8>,
}

#[derive(Debug)]
struct ParsedModule {
    types: Vec<FuncType>,
    func_type_indices: Vec<usize>,
    memory: Option<MemoryDecl>,
    evaluate_func_idx: usize,
    bodies: Vec<ParsedFuncBody>,
    data_segments: Vec<DataSegment>,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_byte(&mut self) -> Result<u8, RuleSandboxError> {
        let b = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| RuleSandboxError::InvalidBytecode("unexpected EOF".to_string()))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], RuleSandboxError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| RuleSandboxError::InvalidBytecode("length overflow".to_string()))?;
        if end > self.bytes.len() {
            return Err(RuleSandboxError::InvalidBytecode(
                "section or slice exceeds module bounds".to_string(),
            ));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u32_leb(&mut self) -> Result<u32, RuleSandboxError> {
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        for _ in 0..5 {
            let byte = self.read_byte()?;
            let low = u32::from(byte & 0x7f);
            if shift == 28 && (byte & 0x70) != 0 {
                return Err(RuleSandboxError::InvalidBytecode(
                    "u32 LEB128 overflow".to_string(),
                ));
            }
            result |= low << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(RuleSandboxError::InvalidBytecode(
            "unterminated u32 LEB128".to_string(),
        ))
    }

    fn read_i32_leb(&mut self) -> Result<i32, RuleSandboxError> {
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        for _ in 0..5 {
            let byte = self.read_byte()?;
            if shift == 28 {
                if (byte & 0x80) != 0 {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "unterminated i32 LEB128".to_string(),
                    ));
                }
                // 第 5 字节仅 4 个有效 bit（bit 0..=3），bit 4..=6 必须与 bit 3 符号位一致。
                let sign_ext = byte & 0x78;
                if sign_ext != 0x00 && sign_ext != 0x78 {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "i32 LEB128 overflow".to_string(),
                    ));
                }
            }
            let low = u32::from(byte & 0x7f);
            result |= low << shift;
            shift += 7;
            if (byte & 0x80) == 0 {
                if shift < 32 && (byte & 0x40) != 0 {
                    result |= !0u32 << shift;
                }
                return Ok(i32::from_ne_bytes(result.to_ne_bytes()));
            }
        }
        Err(RuleSandboxError::InvalidBytecode(
            "unterminated i32 LEB128".to_string(),
        ))
    }

    fn read_name(&mut self) -> Result<String, RuleSandboxError> {
        let len = usize::try_from(self.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("name length overflow".to_string()))?;
        let raw = self.read_bytes(len)?;
        String::from_utf8(raw.to_vec())
            .map_err(|_| RuleSandboxError::InvalidBytecode("invalid UTF-8 name".to_string()))
    }
}

fn parse_module(bytes: &[u8]) -> Result<ParsedModule, RuleSandboxError> {
    if bytes.len() < 8 || bytes[..8] != WASM_MAGIC_AND_VERSION {
        return Err(RuleSandboxError::InvalidBytecode(
            "invalid WebAssembly magic header or unsupported version".to_string(),
        ));
    }
    let mut cur = Cursor::new(bytes);
    let _ = cur.read_bytes(8)?;

    let mut types = Vec::new();
    let mut func_type_indices = Vec::new();
    let mut memory: Option<MemoryDecl> = None;
    let mut evaluate_func_idx: Option<usize> = None;
    let mut bodies = Vec::new();
    let mut data_segments = Vec::new();
    let mut last_section_id: u8 = 0;

    while cur.remaining() > 0 {
        let section_id = cur.read_byte()?;
        let section_len = usize::try_from(cur.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("section length overflow".to_string()))?;
        let section_bytes = cur.read_bytes(section_len)?;
        if section_id != 0 {
            if section_id <= last_section_id {
                return Err(RuleSandboxError::InvalidBytecode(format!(
                    "out-of-order or duplicate wasm section id {section_id}"
                )));
            }
            last_section_id = section_id;
        }
        let mut sc = Cursor::new(section_bytes);
        match section_id {
            0 => {}
            1 => parse_type_section(&mut sc, &mut types)?,
            2 => {
                return Err(RuleSandboxError::HostImportForbidden(
                    "import section is strictly forbidden in rule sandbox".to_string(),
                ));
            }
            3 => parse_function_section(&mut sc, types.len(), &mut func_type_indices)?,
            5 => {
                memory = Some(parse_memory_section(&mut sc)?);
            }
            7 => {
                evaluate_func_idx = parse_export_section(&mut sc, func_type_indices.len())?;
            }
            10 => parse_code_section(&mut sc, &mut bodies)?,
            11 => {
                if memory.is_none() {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "data section present without memory declaration".to_string(),
                    ));
                }
                parse_data_section(&mut sc, &mut data_segments)?;
            }
            other => {
                return Err(RuleSandboxError::InvalidBytecode(format!(
                    "unsupported wasm section id {other}"
                )));
            }
        }
        if section_id != 0 && sc.remaining() != 0 {
            return Err(RuleSandboxError::InvalidBytecode(format!(
                "trailing bytes in wasm section {section_id}"
            )));
        }
    }

    if func_type_indices.len() != bodies.len() {
        return Err(RuleSandboxError::InvalidBytecode(
            "function section count does not match code section count".to_string(),
        ));
    }
    let eval_idx = evaluate_func_idx.ok_or_else(|| {
        RuleSandboxError::InvalidBytecode("module does not export function `evaluate`".to_string())
    })?;
    let ftype = &types[func_type_indices[eval_idx]];
    if ftype.result_count != 1 {
        return Err(RuleSandboxError::InvalidBytecode(format!(
            "`evaluate` must return exactly 1 i32 result, got {}",
            ftype.result_count
        )));
    }

    Ok(ParsedModule {
        types,
        func_type_indices,
        memory,
        evaluate_func_idx: eval_idx,
        bodies,
        data_segments,
    })
}

fn parse_type_section(
    sc: &mut Cursor<'_>,
    types: &mut Vec<FuncType>,
) -> Result<(), RuleSandboxError> {
    let count = usize::try_from(sc.read_u32_leb()?)
        .map_err(|_| RuleSandboxError::InvalidBytecode("type count overflow".to_string()))?;
    for _ in 0..count {
        if sc.read_byte()? != 0x60 {
            return Err(RuleSandboxError::InvalidBytecode(
                "invalid functype marker".to_string(),
            ));
        }
        let param_count = usize::try_from(sc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("param count overflow".to_string()))?;
        if param_count > MAX_LOCALS_PER_FUNC {
            return Err(RuleSandboxError::InvalidBytecode(format!(
                "function param count exceeds limit {MAX_LOCALS_PER_FUNC}"
            )));
        }
        for _ in 0..param_count {
            if sc.read_byte()? != VALTYPE_I32 {
                return Err(RuleSandboxError::InvalidBytecode(
                    "only i32 parameter types are supported".to_string(),
                ));
            }
        }
        let result_count = usize::try_from(sc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("result count overflow".to_string()))?;
        if result_count > 1 {
            return Err(RuleSandboxError::InvalidBytecode(
                "multi-value results are not supported".to_string(),
            ));
        }
        for _ in 0..result_count {
            if sc.read_byte()? != VALTYPE_I32 {
                return Err(RuleSandboxError::InvalidBytecode(
                    "only i32 result types are supported".to_string(),
                ));
            }
        }
        types.push(FuncType {
            param_count,
            result_count,
        });
    }
    Ok(())
}

fn parse_function_section(
    sc: &mut Cursor<'_>,
    type_count: usize,
    out: &mut Vec<usize>,
) -> Result<(), RuleSandboxError> {
    let count = usize::try_from(sc.read_u32_leb()?)
        .map_err(|_| RuleSandboxError::InvalidBytecode("func count overflow".to_string()))?;
    for _ in 0..count {
        let idx = usize::try_from(sc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("type idx overflow".to_string()))?;
        if idx >= type_count {
            return Err(RuleSandboxError::InvalidBytecode(
                "function references out-of-bounds type index".to_string(),
            ));
        }
        out.push(idx);
    }
    Ok(())
}

fn parse_memory_section(sc: &mut Cursor<'_>) -> Result<MemoryDecl, RuleSandboxError> {
    let count = sc.read_u32_leb()?;
    if count != 1 {
        return Err(RuleSandboxError::InvalidBytecode(format!(
            "expected exactly 1 memory declaration, got {count}"
        )));
    }
    let flags = sc.read_byte()?;
    let min_pages = sc.read_u32_leb()?;
    let max_pages = match flags {
        0x00 => None,
        0x01 => {
            let max = sc.read_u32_leb()?;
            if max < min_pages {
                return Err(RuleSandboxError::InvalidBytecode(
                    "memory max_pages < min_pages".to_string(),
                ));
            }
            Some(max)
        }
        _ => {
            return Err(RuleSandboxError::InvalidBytecode(format!(
                "unsupported memory limits flags {flags:#x}"
            )));
        }
    };
    Ok(MemoryDecl {
        min_pages,
        max_pages,
    })
}

fn parse_export_section(
    sc: &mut Cursor<'_>,
    func_count: usize,
) -> Result<Option<usize>, RuleSandboxError> {
    let count = usize::try_from(sc.read_u32_leb()?)
        .map_err(|_| RuleSandboxError::InvalidBytecode("export count overflow".to_string()))?;
    let mut eval_idx = None;
    for _ in 0..count {
        let name = sc.read_name()?;
        let kind = sc.read_byte()?;
        let idx = usize::try_from(sc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("export idx overflow".to_string()))?;
        if name == "evaluate" && kind == 0x00 {
            if eval_idx.is_some() {
                return Err(RuleSandboxError::InvalidBytecode(
                    "duplicate export `evaluate`".to_string(),
                ));
            }
            if idx >= func_count {
                return Err(RuleSandboxError::InvalidBytecode(
                    "exported `evaluate` function index out of bounds".to_string(),
                ));
            }
            eval_idx = Some(idx);
        }
    }
    Ok(eval_idx)
}

fn parse_code_section(
    sc: &mut Cursor<'_>,
    bodies: &mut Vec<ParsedFuncBody>,
) -> Result<(), RuleSandboxError> {
    let count = usize::try_from(sc.read_u32_leb()?)
        .map_err(|_| RuleSandboxError::InvalidBytecode("code count overflow".to_string()))?;
    for _ in 0..count {
        let body_size = usize::try_from(sc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("body size overflow".to_string()))?;
        let body_bytes = sc.read_bytes(body_size)?;
        let mut bc = Cursor::new(body_bytes);
        let local_decls = usize::try_from(bc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("local decl overflow".to_string()))?;
        let mut extra_locals: usize = 0;
        for _ in 0..local_decls {
            let n = usize::try_from(bc.read_u32_leb()?)
                .map_err(|_| RuleSandboxError::InvalidBytecode("local count overflow".to_string()))?;
            let ty = bc.read_byte()?;
            if ty != VALTYPE_I32 {
                return Err(RuleSandboxError::InvalidBytecode(
                    "only i32 locals are supported".to_string(),
                ));
            }
            extra_locals = extra_locals.checked_add(n).ok_or_else(|| {
                RuleSandboxError::InvalidBytecode("local count overflow".to_string())
            })?;
            if extra_locals > MAX_LOCALS_PER_FUNC {
                return Err(RuleSandboxError::InvalidBytecode(format!(
                    "function locals exceed limit {MAX_LOCALS_PER_FUNC}"
                )));
            }
        }
        let code = bc.read_bytes(bc.remaining())?.to_vec();
        bodies.push(ParsedFuncBody { extra_locals, code });
    }
    Ok(())
}

fn parse_data_section(
    sc: &mut Cursor<'_>,
    segments: &mut Vec<DataSegment>,
) -> Result<(), RuleSandboxError> {
    let count = usize::try_from(sc.read_u32_leb()?)
        .map_err(|_| RuleSandboxError::InvalidBytecode("data count overflow".to_string()))?;
    for _ in 0..count {
        let mode = sc.read_u32_leb()?;
        if mode != 0 {
            return Err(RuleSandboxError::InvalidBytecode(
                "only active memory 0 data segments are supported".to_string(),
            ));
        }
        if sc.read_byte()? != 0x41 {
            return Err(RuleSandboxError::InvalidBytecode(
                "data segment offset must be i32.const".to_string(),
            ));
        }
        let offset_i32 = sc.read_i32_leb()?;
        let offset = usize::try_from(offset_i32).map_err(|_| {
            RuleSandboxError::InvalidBytecode("negative data segment offset".to_string())
        })?;
        if sc.read_byte()? != 0x0b {
            return Err(RuleSandboxError::InvalidBytecode(
                "missing end opcode in data segment offset expr".to_string(),
            ));
        }
        let len = usize::try_from(sc.read_u32_leb()?)
            .map_err(|_| RuleSandboxError::InvalidBytecode("data length overflow".to_string()))?;
        let bytes = sc.read_bytes(len)?.to_vec();
        segments.push(DataSegment { offset, bytes });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Instr {
    Unreachable,
    Nop,
    Block {
        result_arity: usize,
        end_pc: usize,
    },
    Loop {
        result_arity: usize,
        end_pc: usize,
    },
    If {
        result_arity: usize,
        else_pc: Option<usize>,
        end_pc: usize,
    },
    Else {
        end_pc: usize,
    },
    End,
    Br(usize),
    BrIf(usize),
    Return,
    Drop,
    Select,
    LocalGet(usize),
    LocalSet(usize),
    LocalTee(usize),
    I32Load(usize),
    I32Load8U(usize),
    I32Store(usize),
    I32Store8(usize),
    MemorySize,
    MemoryGrow,
    I32Const(i32),
    I32Eqz,
    I32Eq,
    I32Ne,
    I32LtS,
    I32LtU,
    I32GtS,
    I32GtU,
    I32LeS,
    I32LeU,
    I32GeS,
    I32GeU,
    I32Add,
    I32Sub,
    I32Mul,
    I32DivS,
    I32DivU,
    I32RemS,
    I32RemU,
    I32And,
    I32Or,
    I32Xor,
    I32Shl,
    I32ShrS,
    I32ShrU,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenBlockKind {
    Function,
    Block,
    Loop,
    If,
}

struct OpenBlock {
    kind: OpenBlockKind,
    result_arity: usize,
    start_pc: usize,
    else_pc: Option<usize>,
}

fn parse_block_arity(bt: u8) -> Result<usize, RuleSandboxError> {
    match bt {
        BLOCKTYPE_VOID => Ok(0),
        VALTYPE_I32 => Ok(1),
        _ => Err(RuleSandboxError::InvalidBytecode(
            "unsupported block type".to_string(),
        )),
    }
}

fn decode_instructions(
    code: &[u8],
    total_locals: usize,
    has_memory: bool,
) -> Result<Vec<Instr>, RuleSandboxError> {
    let mut cur = Cursor::new(code);
    let mut instrs = Vec::new();
    let mut blocks = vec![OpenBlock {
        kind: OpenBlockKind::Function,
        result_arity: 1,
        start_pc: 0,
        else_pc: None,
    }];

    while cur.remaining() > 0 {
        if instrs.len() >= MAX_INSTRUCTIONS_PER_FUNC {
            return Err(RuleSandboxError::InvalidBytecode(format!(
                "function exceeds max instruction count {MAX_INSTRUCTIONS_PER_FUNC}"
            )));
        }
        let op = cur.read_byte()?;
        let pc = instrs.len();
        let instr = match op {
            0x00 => Instr::Unreachable,
            0x01 => Instr::Nop,
            0x02 | 0x03 | 0x04 => {
                let result_arity = parse_block_arity(cur.read_byte()?)?;
                if blocks.len() >= MAX_CONTROL_DEPTH {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "control nesting depth exceeded".to_string(),
                    ));
                }
                let kind = match op {
                    0x02 => OpenBlockKind::Block,
                    0x03 => OpenBlockKind::Loop,
                    _ => OpenBlockKind::If,
                };
                blocks.push(OpenBlock {
                    kind,
                    result_arity,
                    start_pc: pc,
                    else_pc: None,
                });
                match op {
                    0x02 => Instr::Block {
                        result_arity,
                        end_pc: 0,
                    },
                    0x03 => Instr::Loop {
                        result_arity,
                        end_pc: 0,
                    },
                    _ => Instr::If {
                        result_arity,
                        else_pc: None,
                        end_pc: 0,
                    },
                }
            }
            0x05 => {
                let top = blocks.last_mut().ok_or_else(|| {
                    RuleSandboxError::InvalidBytecode("unexpected `else` without `if`".to_string())
                })?;
                if top.kind != OpenBlockKind::If || top.else_pc.is_some() {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "misplaced `else` opcode".to_string(),
                    ));
                }
                top.else_pc = Some(pc);
                if let Instr::If { else_pc, .. } = &mut instrs[top.start_pc] {
                    *else_pc = Some(pc);
                }
                Instr::Else { end_pc: 0 }
            }
            0x0b => {
                close_control_block(&mut blocks, &mut instrs, pc, cur.remaining())?;
                Instr::End
            }
            0x0c | 0x0d => {
                let depth = usize::try_from(cur.read_u32_leb()?)
                    .map_err(|_| RuleSandboxError::InvalidBytecode("br depth overflow".to_string()))?;
                if depth >= blocks.len() {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "br depth out of bounds".to_string(),
                    ));
                }
                if op == 0x0c {
                    Instr::Br(depth)
                } else {
                    Instr::BrIf(depth)
                }
            }
            0x0f => Instr::Return,
            0x1a => Instr::Drop,
            0x1b => Instr::Select,
            0x20 | 0x21 | 0x22 => {
                let idx = usize::try_from(cur.read_u32_leb()?)
                    .map_err(|_| RuleSandboxError::InvalidBytecode("local idx overflow".to_string()))?;
                if idx >= total_locals {
                    return Err(RuleSandboxError::InvalidBytecode(
                        "local index out of bounds".to_string(),
                    ));
                }
                match op {
                    0x20 => Instr::LocalGet(idx),
                    0x21 => Instr::LocalSet(idx),
                    _ => Instr::LocalTee(idx),
                }
            }
            0x28 | 0x2d | 0x36 | 0x3a | 0x3f | 0x40 => {
                decode_memory_opcode(op, &mut cur, has_memory)?
            }
            0x41 => Instr::I32Const(cur.read_i32_leb()?),
            other => decode_numeric_opcode(other)?,
        };
        instrs.push(instr);
    }

    if !blocks.is_empty() {
        return Err(RuleSandboxError::InvalidBytecode(
            "unclosed control block (missing `end`)".to_string(),
        ));
    }
    Ok(instrs)
}

fn decode_memory_opcode(
    op: u8,
    cur: &mut Cursor<'_>,
    has_memory: bool,
) -> Result<Instr, RuleSandboxError> {
    if !has_memory {
        return Err(RuleSandboxError::InvalidBytecode(
            "memory instruction used without declared memory".to_string(),
        ));
    }
    match op {
        0x28 | 0x2d | 0x36 | 0x3a => {
            let align = cur.read_u32_leb()?;
            let max_align = if op == 0x28 || op == 0x36 { 2 } else { 0 };
            if align > max_align {
                return Err(RuleSandboxError::InvalidBytecode(format!(
                    "memarg alignment {align} exceeds natural alignment {max_align}"
                )));
            }
            let offset = usize::try_from(cur.read_u32_leb()?)
                .map_err(|_| RuleSandboxError::InvalidBytecode("memarg offset overflow".to_string()))?;
            Ok(match op {
                0x28 => Instr::I32Load(offset),
                0x2d => Instr::I32Load8U(offset),
                0x36 => Instr::I32Store(offset),
                _ => Instr::I32Store8(offset),
            })
        }
        0x3f | 0x40 => {
            if cur.read_byte()? != 0x00 {
                return Err(RuleSandboxError::InvalidBytecode(
                    "memory.size/grow reserved byte must be 0x00".to_string(),
                ));
            }
            Ok(if op == 0x3f {
                Instr::MemorySize
            } else {
                Instr::MemoryGrow
            })
        }
        _ => Err(RuleSandboxError::InvalidBytecode(
            "unexpected memory opcode".to_string(),
        )),
    }
}

fn close_control_block(
    blocks: &mut Vec<OpenBlock>,
    instrs: &mut [Instr],
    pc: usize,
    remaining_bytes: usize,
) -> Result<(), RuleSandboxError> {
    let closed = blocks
        .pop()
        .ok_or_else(|| RuleSandboxError::InvalidBytecode("unexpected `end` opcode".to_string()))?;
    match closed.kind {
        OpenBlockKind::Function => {
            if remaining_bytes != 0 {
                return Err(RuleSandboxError::InvalidBytecode(
                    "trailing bytes after function `end`".to_string(),
                ));
            }
        }
        OpenBlockKind::Block => {
            if let Instr::Block { end_pc, .. } = &mut instrs[closed.start_pc] {
                *end_pc = pc;
            }
        }
        OpenBlockKind::Loop => {
            if let Instr::Loop { end_pc, .. } = &mut instrs[closed.start_pc] {
                *end_pc = pc;
            }
        }
        OpenBlockKind::If => {
            if closed.result_arity > 0 && closed.else_pc.is_none() {
                return Err(RuleSandboxError::InvalidBytecode(
                    "if block with i32 result requires an else branch".to_string(),
                ));
            }
            if let Instr::If { end_pc, .. } = &mut instrs[closed.start_pc] {
                *end_pc = pc;
            }
            if let Some(ep) = closed.else_pc {
                if let Instr::Else { end_pc } = &mut instrs[ep] {
                    *end_pc = pc;
                }
            }
        }
    }
    Ok(())
}

fn decode_numeric_opcode(op: u8) -> Result<Instr, RuleSandboxError> {
    match op {
        0x45 => Ok(Instr::I32Eqz),
        0x46 => Ok(Instr::I32Eq),
        0x47 => Ok(Instr::I32Ne),
        0x48 => Ok(Instr::I32LtS),
        0x49 => Ok(Instr::I32LtU),
        0x4a => Ok(Instr::I32GtS),
        0x4b => Ok(Instr::I32GtU),
        0x4c => Ok(Instr::I32LeS),
        0x4d => Ok(Instr::I32LeU),
        0x4e => Ok(Instr::I32GeS),
        0x4f => Ok(Instr::I32GeU),
        0x6a => Ok(Instr::I32Add),
        0x6b => Ok(Instr::I32Sub),
        0x6c => Ok(Instr::I32Mul),
        0x6d => Ok(Instr::I32DivS),
        0x6e => Ok(Instr::I32DivU),
        0x6f => Ok(Instr::I32RemS),
        0x70 => Ok(Instr::I32RemU),
        0x71 => Ok(Instr::I32And),
        0x72 => Ok(Instr::I32Or),
        0x73 => Ok(Instr::I32Xor),
        0x74 => Ok(Instr::I32Shl),
        0x75 => Ok(Instr::I32ShrS),
        0x76 => Ok(Instr::I32ShrU),
        other => Err(RuleSandboxError::InvalidBytecode(format!(
            "unsupported wasm opcode {other:#04x}"
        ))),
    }
}

#[derive(Debug, Clone, Copy)]
struct LabelFrame {
    is_loop: bool,
    result_arity: usize,
    stack_height: usize,
    continue_pc: usize,
    end_pc: usize,
}

pub(super) fn execute_evaluate_module(
    wasm_bytes: &[u8],
    input: &RuleEvaluationInput,
    limits: RuleSandboxLimits,
) -> Result<RuleEvaluationOutput, RuleSandboxError> {
    let module = parse_module(wasm_bytes)?;
    let func_type = &module.types[module.func_type_indices[module.evaluate_func_idx]];
    if input.args.len() != func_type.param_count {
        return Err(RuleSandboxError::InvalidBytecode(format!(
            "`evaluate` expects {} i32 arg(s), got {}",
            func_type.param_count,
            input.args.len()
        )));
    }

    let (mut memory, max_pages_declared) = init_linear_memory(&module, input, limits)?;

    let body = &module.bodies[module.evaluate_func_idx];
    let total_locals = func_type
        .param_count
        .checked_add(body.extra_locals)
        .ok_or_else(|| RuleSandboxError::InvalidBytecode("local count overflow".to_string()))?;
    if total_locals > MAX_LOCALS_PER_FUNC {
        return Err(RuleSandboxError::InvalidBytecode(format!(
            "total locals ({total_locals}) exceed limit {MAX_LOCALS_PER_FUNC}"
        )));
    }
    let instrs = decode_instructions(&body.code, total_locals, module.memory.is_some())?;

    let mut locals = vec![0i32; total_locals];
    for (i, val) in input.args.iter().enumerate() {
        locals[i] = *val;
    }

    let mut stack: Vec<i32> = Vec::new();
    let mut frames: Vec<LabelFrame> = vec![LabelFrame {
        is_loop: false,
        result_arity: 1,
        stack_height: 0,
        continue_pc: instrs.len().saturating_sub(1),
        end_pc: instrs.len().saturating_sub(1),
    }];
    let mut pc: usize = 0;
    let mut fuel_consumed: u64 = 0;

    while pc < instrs.len() {
        fuel_consumed = fuel_consumed.saturating_add(1);
        if fuel_consumed > limits.max_fuel {
            return Err(RuleSandboxError::FuelExhausted {
                limit: limits.max_fuel,
            });
        }
        match instrs[pc] {
            Instr::Unreachable => return Err(RuleSandboxError::Trap("unreachable".to_string())),
            Instr::Nop => pc += 1,
            instr @ (Instr::Block { .. }
            | Instr::Loop { .. }
            | Instr::If { .. }
            | Instr::Else { .. }
            | Instr::End) => {
                if !exec_structured_control(instr, &mut frames, &mut stack, &mut pc)? {
                    break;
                }
            }
            Instr::Br(depth) => {
                if !branch_to(&mut frames, &mut stack, depth, &mut pc)? {
                    break;
                }
            }
            Instr::BrIf(depth) => {
                let cond = pop_i32(&mut stack)?;
                if cond != 0 {
                    if !branch_to(&mut frames, &mut stack, depth, &mut pc)? {
                        break;
                    }
                } else {
                    pc += 1;
                }
            }
            Instr::Return => {
                let depth = frames.len().saturating_sub(1);
                let _ = branch_to(&mut frames, &mut stack, depth, &mut pc)?;
                break;
            }
            Instr::Drop => {
                let _ = pop_i32(&mut stack)?;
                pc += 1;
            }
            Instr::Select => {
                let cond = pop_i32(&mut stack)?;
                let v2 = pop_i32(&mut stack)?;
                let v1 = pop_i32(&mut stack)?;
                push_i32(&mut stack, if cond != 0 { v1 } else { v2 }, limits.max_stack_depth)?;
                pc += 1;
            }
            Instr::LocalGet(idx) => {
                push_i32(&mut stack, locals[idx], limits.max_stack_depth)?;
                pc += 1;
            }
            Instr::LocalSet(idx) => {
                locals[idx] = pop_i32(&mut stack)?;
                pc += 1;
            }
            Instr::LocalTee(idx) => {
                let v = *stack
                    .last()
                    .ok_or_else(|| RuleSandboxError::Trap("operand stack underflow".to_string()))?;
                locals[idx] = v;
                pc += 1;
            }
            instr @ (Instr::I32Load(_)
            | Instr::I32Load8U(_)
            | Instr::I32Store(_)
            | Instr::I32Store8(_)
            | Instr::MemorySize
            | Instr::MemoryGrow) => {
                exec_memory_instr(instr, &mut memory, max_pages_declared, &mut stack, limits)?;
                pc += 1;
            }
            Instr::I32Const(v) => {
                push_i32(&mut stack, v, limits.max_stack_depth)?;
                pc += 1;
            }
            Instr::I32Eqz => {
                let a = pop_i32(&mut stack)?;
                push_i32(&mut stack, i32::from(a == 0), limits.max_stack_depth)?;
                pc += 1;
            }
            other => {
                exec_binary_i32(&other, &mut stack, limits.max_stack_depth)?;
                pc += 1;
            }
        }
    }

    if stack.len() != 1 {
        return Err(RuleSandboxError::Trap(format!(
            "operand stack imbalance at function exit: expected 1 value, got {}",
            stack.len()
        )));
    }
    let raw_return = pop_i32(&mut stack)?;
    let decision = if raw_return != 0 {
        RuleDecision::Allow
    } else {
        RuleDecision::Deny
    };
    Ok(RuleEvaluationOutput {
        decision,
        raw_return,
        fuel_consumed,
        memory_bytes_allocated: memory.len(),
    })
}

fn exec_structured_control(
    instr: Instr,
    frames: &mut Vec<LabelFrame>,
    stack: &mut Vec<i32>,
    pc: &mut usize,
) -> Result<bool, RuleSandboxError> {
    match instr {
        Instr::Block {
            result_arity,
            end_pc,
        } => {
            frames.push(LabelFrame {
                is_loop: false,
                result_arity,
                stack_height: stack.len(),
                continue_pc: end_pc,
                end_pc,
            });
            *pc += 1;
        }
        Instr::Loop {
            result_arity,
            end_pc,
        } => {
            frames.push(LabelFrame {
                is_loop: true,
                result_arity,
                stack_height: stack.len(),
                continue_pc: *pc + 1,
                end_pc,
            });
            *pc += 1;
        }
        Instr::If {
            result_arity,
            else_pc,
            end_pc,
        } => {
            let cond = pop_i32(stack)?;
            if cond != 0 {
                frames.push(LabelFrame {
                    is_loop: false,
                    result_arity,
                    stack_height: stack.len(),
                    continue_pc: end_pc,
                    end_pc,
                });
                *pc += 1;
            } else if let Some(ep) = else_pc {
                frames.push(LabelFrame {
                    is_loop: false,
                    result_arity,
                    stack_height: stack.len(),
                    continue_pc: end_pc,
                    end_pc,
                });
                *pc = ep + 1;
            } else {
                *pc = end_pc + 1;
            }
        }
        Instr::Else { end_pc } => {
            let frame = frames
                .pop()
                .ok_or_else(|| RuleSandboxError::Trap("control stack underflow".to_string()))?;
            verify_block_stack(stack, frame)?;
            *pc = end_pc + 1;
        }
        Instr::End => {
            let frame = frames
                .pop()
                .ok_or_else(|| RuleSandboxError::Trap("control stack underflow".to_string()))?;
            verify_block_stack(stack, frame)?;
            if frames.is_empty() {
                return Ok(false);
            }
            *pc += 1;
        }
        _ => {}
    }
    Ok(true)
}

fn verify_block_stack(stack: &[i32], frame: LabelFrame) -> Result<(), RuleSandboxError> {
    let expected = frame.stack_height.saturating_add(frame.result_arity);
    if stack.len() != expected {
        return Err(RuleSandboxError::Trap(format!(
            "operand stack imbalance at block boundary: expected {expected}, got {}",
            stack.len()
        )));
    }
    Ok(())
}

fn init_linear_memory(
    module: &ParsedModule,
    input: &RuleEvaluationInput,
    limits: RuleSandboxLimits,
) -> Result<(Vec<u8>, Option<u32>), RuleSandboxError> {
    let (mut memory, max_pages_declared) = match &module.memory {
        Some(decl) => {
            let requested = usize::try_from(decl.min_pages)
                .ok()
                .and_then(|p| p.checked_mul(WASM_PAGE_BYTES))
                .ok_or(RuleSandboxError::MemoryLimitExceeded {
                    requested_bytes: usize::MAX,
                    limit_bytes: limits.max_memory_bytes,
                })?;
            if requested > limits.max_memory_bytes {
                return Err(RuleSandboxError::MemoryLimitExceeded {
                    requested_bytes: requested,
                    limit_bytes: limits.max_memory_bytes,
                });
            }
            (vec![0u8; requested], decl.max_pages)
        }
        None => (Vec::new(), Some(0)),
    };

    for seg in &module.data_segments {
        let end = seg
            .offset
            .checked_add(seg.bytes.len())
            .ok_or_else(|| RuleSandboxError::Trap("data segment offset overflow".to_string()))?;
        if end > memory.len() {
            return Err(RuleSandboxError::MemoryLimitExceeded {
                requested_bytes: end,
                limit_bytes: memory.len(),
            });
        }
        memory[seg.offset..end].copy_from_slice(&seg.bytes);
    }

    if !input.memory_input.is_empty() {
        if input.memory_input.len() > memory.len() {
            return Err(RuleSandboxError::MemoryLimitExceeded {
                requested_bytes: input.memory_input.len(),
                limit_bytes: memory.len(),
            });
        }
        memory[..input.memory_input.len()].copy_from_slice(&input.memory_input);
    }

    Ok((memory, max_pages_declared))
}

fn exec_memory_instr(
    instr: Instr,
    memory: &mut Vec<u8>,
    max_pages_declared: Option<u32>,
    stack: &mut Vec<i32>,
    limits: RuleSandboxLimits,
) -> Result<(), RuleSandboxError> {
    match instr {
        Instr::I32Load(offset) => {
            let base = pop_addr(stack)?;
            let addr = check_mem_range(base, offset, 4, memory.len())?;
            let val = i32::from_le_bytes([
                memory[addr],
                memory[addr + 1],
                memory[addr + 2],
                memory[addr + 3],
            ]);
            push_i32(stack, val, limits.max_stack_depth)
        }
        Instr::I32Load8U(offset) => {
            let base = pop_addr(stack)?;
            let addr = check_mem_range(base, offset, 1, memory.len())?;
            push_i32(stack, i32::from(memory[addr]), limits.max_stack_depth)
        }
        Instr::I32Store(offset) => {
            let val = pop_i32(stack)?;
            let base = pop_addr(stack)?;
            let addr = check_mem_range(base, offset, 4, memory.len())?;
            memory[addr..addr + 4].copy_from_slice(&val.to_le_bytes());
            Ok(())
        }
        Instr::I32Store8(offset) => {
            let val = pop_i32(stack)?;
            let base = pop_addr(stack)?;
            let addr = check_mem_range(base, offset, 1, memory.len())?;
            memory[addr] = val.to_le_bytes()[0];
            Ok(())
        }
        Instr::MemorySize => {
            let pages = i32::try_from(memory.len() / WASM_PAGE_BYTES)
                .map_err(|_| RuleSandboxError::Trap("memory page count overflow".to_string()))?;
            push_i32(stack, pages, limits.max_stack_depth)
        }
        Instr::MemoryGrow => {
            let delta_i32 = pop_i32(stack)?;
            let delta = usize::try_from(delta_i32).map_err(|_| {
                RuleSandboxError::MemoryLimitExceeded {
                    requested_bytes: usize::MAX,
                    limit_bytes: limits.max_memory_bytes,
                }
            })?;
            let cur_pages = memory.len() / WASM_PAGE_BYTES;
            let new_pages = cur_pages
                .checked_add(delta)
                .ok_or(RuleSandboxError::MemoryLimitExceeded {
                    requested_bytes: usize::MAX,
                    limit_bytes: limits.max_memory_bytes,
                })?;
            let new_bytes = new_pages
                .checked_mul(WASM_PAGE_BYTES)
                .ok_or(RuleSandboxError::MemoryLimitExceeded {
                    requested_bytes: usize::MAX,
                    limit_bytes: limits.max_memory_bytes,
                })?;
            if let Some(max_p) = max_pages_declared {
                let max_p_usize = usize::try_from(max_p).unwrap_or(usize::MAX);
                if new_pages > max_p_usize {
                    let effective_limit = max_p_usize
                        .saturating_mul(WASM_PAGE_BYTES)
                        .min(limits.max_memory_bytes);
                    return Err(RuleSandboxError::MemoryLimitExceeded {
                        requested_bytes: new_bytes,
                        limit_bytes: effective_limit,
                    });
                }
            }
            if new_bytes > limits.max_memory_bytes {
                return Err(RuleSandboxError::MemoryLimitExceeded {
                    requested_bytes: new_bytes,
                    limit_bytes: limits.max_memory_bytes,
                });
            }
            memory.resize(new_bytes, 0);
            let prev = i32::try_from(cur_pages).unwrap_or(-1);
            push_i32(stack, prev, limits.max_stack_depth)
        }
        _ => Err(RuleSandboxError::InvalidBytecode(
            "unexpected non-memory opcode".to_string(),
        )),
    }
}

/// 按 WASM 1.0 规范执行 `br`/`br_if`/`return`：保留目标标签 arity 个返回值并回退操作数栈。
fn branch_to(
    frames: &mut Vec<LabelFrame>,
    stack: &mut Vec<i32>,
    depth: usize,
    pc: &mut usize,
) -> Result<bool, RuleSandboxError> {
    if depth >= frames.len() {
        return Err(RuleSandboxError::Trap(
            "branch depth exceeds active control frames".to_string(),
        ));
    }
    let target_idx = frames.len() - 1 - depth;
    let target = frames[target_idx];
    let branch_arity = if target.is_loop {
        0
    } else {
        target.result_arity
    };
    let carried = if branch_arity == 1 {
        Some(pop_i32(stack)?)
    } else {
        None
    };
    if stack.len() < target.stack_height {
        return Err(RuleSandboxError::Trap(
            "operand stack underflow during branch unwind".to_string(),
        ));
    }
    stack.truncate(target.stack_height);
    if let Some(v) = carried {
        stack.push(v);
    }

    if target_idx == 0 {
        frames.clear();
        return Ok(false);
    }
    if target.is_loop {
        frames.truncate(target_idx + 1);
        *pc = target.continue_pc;
    } else {
        frames.truncate(target_idx);
        *pc = target.end_pc + 1;
    }
    Ok(true)
}

fn pop_i32(stack: &mut Vec<i32>) -> Result<i32, RuleSandboxError> {
    stack
        .pop()
        .ok_or_else(|| RuleSandboxError::Trap("operand stack underflow".to_string()))
}

fn pop_addr(stack: &mut Vec<i32>) -> Result<usize, RuleSandboxError> {
    let raw = pop_i32(stack)?;
    let u = u32::from_ne_bytes(raw.to_ne_bytes());
    usize::try_from(u).map_err(|_| RuleSandboxError::Trap("memory address overflow".to_string()))
}

fn push_i32(stack: &mut Vec<i32>, val: i32, max_depth: usize) -> Result<(), RuleSandboxError> {
    if stack.len() >= max_depth {
        return Err(RuleSandboxError::Trap(format!(
            "operand stack overflow (limit={max_depth})"
        )));
    }
    stack.push(val);
    Ok(())
}

fn check_mem_range(
    base: usize,
    offset: usize,
    width: usize,
    mem_len: usize,
) -> Result<usize, RuleSandboxError> {
    let addr = base
        .checked_add(offset)
        .ok_or_else(|| RuleSandboxError::Trap("memory address overflow".to_string()))?;
    let end = addr
        .checked_add(width)
        .ok_or_else(|| RuleSandboxError::Trap("memory access range overflow".to_string()))?;
    if end > mem_len {
        return Err(RuleSandboxError::Trap(format!(
            "out-of-bounds memory access at {addr}..{end} (len={mem_len})"
        )));
    }
    Ok(addr)
}

fn exec_binary_i32(
    instr: &Instr,
    stack: &mut Vec<i32>,
    max_depth: usize,
) -> Result<(), RuleSandboxError> {
    let b = pop_i32(stack)?;
    let a = pop_i32(stack)?;
    let au = u32::from_ne_bytes(a.to_ne_bytes());
    let bu = u32::from_ne_bytes(b.to_ne_bytes());
    let res = match instr {
        Instr::I32Eq => i32::from(a == b),
        Instr::I32Ne => i32::from(a != b),
        Instr::I32LtS => i32::from(a < b),
        Instr::I32LtU => i32::from(au < bu),
        Instr::I32GtS => i32::from(a > b),
        Instr::I32GtU => i32::from(au > bu),
        Instr::I32LeS => i32::from(a <= b),
        Instr::I32LeU => i32::from(au <= bu),
        Instr::I32GeS => i32::from(a >= b),
        Instr::I32GeU => i32::from(au >= bu),
        Instr::I32Add => a.wrapping_add(b),
        Instr::I32Sub => a.wrapping_sub(b),
        Instr::I32Mul => a.wrapping_mul(b),
        Instr::I32DivS => {
            if b == 0 {
                return Err(RuleSandboxError::Trap("integer divide by zero".to_string()));
            }
            if a == i32::MIN && b == -1 {
                return Err(RuleSandboxError::Trap("integer overflow in i32.div_s".to_string()));
            }
            a.wrapping_div(b)
        }
        Instr::I32DivU => {
            if bu == 0 {
                return Err(RuleSandboxError::Trap("integer divide by zero".to_string()));
            }
            i32::from_ne_bytes((au / bu).to_ne_bytes())
        }
        Instr::I32RemS => {
            if b == 0 {
                return Err(RuleSandboxError::Trap("integer divide by zero".to_string()));
            }
            if a == i32::MIN && b == -1 {
                0
            } else {
                a.wrapping_rem(b)
            }
        }
        Instr::I32RemU => {
            if bu == 0 {
                return Err(RuleSandboxError::Trap("integer divide by zero".to_string()));
            }
            i32::from_ne_bytes((au % bu).to_ne_bytes())
        }
        Instr::I32And => a & b,
        Instr::I32Or => a | b,
        Instr::I32Xor => a ^ b,
        Instr::I32Shl => a.wrapping_shl(bu),
        Instr::I32ShrS => a.wrapping_shr(bu),
        Instr::I32ShrU => i32::from_ne_bytes(au.wrapping_shr(bu & 31).to_ne_bytes()),
        _ => {
            return Err(RuleSandboxError::InvalidBytecode(
                "unexpected non-binary opcode".to_string(),
            ));
        }
    };
    push_i32(stack, res, max_depth)
}
