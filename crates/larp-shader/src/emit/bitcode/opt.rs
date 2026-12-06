//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables (the lists of view slots, the views' shifts and strides).
//!   The handles and bounds made from a slot so read are then one value
//!   for [`REUSE`]. A read whose first place is inside a branch or a loop
//!   stays there. Not by the view's kind alone: a program can hold a
//!   writable view of memory its read-only views lie in (one of the whole
//!   graphics heap, where its constants are).
//!
//! Which passes run is `emit::shader_opt()` (`LARP_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::HashMap;

use super::{
    Attr, Bin, Cast, Const, Func, MdDef, Module, Op, Term, Ty, TypeDef, V, for_each_operand, pred,
    successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub const FIXED: u32 = 64;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | FIXED;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// Native 16-bit (`half` or `i16`) types.
    pub low_precision: bool,
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    Gep(Ty, V, Vec<V>),
    Load(V),
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    /// Immediate dominator of each block (`usize::MAX` if unreachable; `0` for entry).
    idom: Vec<usize>,
}

/// Whether `a` dominates `b` according to `idom`.
fn dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
    if a == b {
        return true;
    }
    if a == usize::MAX || b == usize::MAX {
        return false;
    }
    while b != 0 {
        let p = idom[b];
        if p == a {
            return true;
        }
        if p == b || p == usize::MAX {
            return false;
        }
        b = p;
    }
    a == 0
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: HashMap<V, bool>,
    compares: HashMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes);
                if passes & (REUSE | FIXED) == (REUSE | FIXED) {
                    changed |= self.hoist_loops(passes);
                    changed |= self.hoist_common_host_tables();
                }
                if passes & FOLD != 0 {
                    changed |= self.prune();
                    changed |= self.simplify_cfg();
                }
                if !changed {
                    break;
                }
            }
            if passes & LOADS != 0 && self.coalesce_loads() {
                self.merge(passes);
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
            idom,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, learned: &mut Learned, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, learned, depth - 1);
                self.learn(b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, learned, depth - 1);
                self.learn(b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    learned.compares.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// Sound unsigned upper bound for a 32-bit integer value `v` (wrapping-safe;
    /// returns `u32::MAX` for unknown or non-`i32` values). Used to eliminate
    /// provably redundant `UMin` clamps, redundant `And` masks, and constant
    /// unsigned comparisons.
    fn known_umax(&self, v: V, depth: u32) -> u32 {
        if let Some((bits, k)) = self.int_k(v) {
            return if bits <= 32 { k as u32 } else { u32::MAX };
        }
        if depth == 0 {
            return u32::MAX;
        }
        let V::Inst(i) = v else {
            return u32::MAX;
        };
        let inst = &self.insts[i as usize];
        if self.int_bits(inst.ty) != Some(32) {
            return u32::MAX;
        }
        let next = depth - 1;
        match &inst.op {
            Op::Bin(Bin::And, a, b) => self.known_umax(*a, next).min(self.known_umax(*b, next)),
            Op::Bin(Bin::LShr, a, b) => match self.int_k(*b) {
                Some((_, s)) if s < 32 => self.known_umax(*a, next) >> (s as u32),
                _ => u32::MAX,
            },
            Op::Bin(Bin::Shl, a, b) => match self.int_k(*b) {
                Some((_, s)) if s < 32 => {
                    let shifted = u64::from(self.known_umax(*a, next)) << (s as u32);
                    if shifted <= u64::from(u32::MAX) {
                        shifted as u32
                    } else {
                        u32::MAX
                    }
                }
                _ => u32::MAX,
            },
            Op::Bin(Bin::Add, a, b) => {
                let sum = u64::from(self.known_umax(*a, next)) + u64::from(self.known_umax(*b, next));
                if sum <= u64::from(u32::MAX) {
                    sum as u32
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::Or, a, b) => {
                let u = self.known_umax(*a, next) | self.known_umax(*b, next);
                if u == 0 { 0 } else { u32::MAX >> u.leading_zeros() }
            }
            Op::Bin(Bin::UDiv, a, b) => match self.int_k(*b) {
                Some((_, d)) if d > 0 && d <= u64::from(u32::MAX) => {
                    self.known_umax(*a, next) / (d as u32)
                }
                _ => u32::MAX,
            },
            Op::Bin(Bin::URem, _, b) => match self.int_k(*b) {
                Some((_, d)) if d > 0 && d <= u64::from(u32::MAX) => (d as u32) - 1,
                _ => u32::MAX,
            },
            Op::Select(_, t, f) => self.known_umax(*t, next).max(self.known_umax(*f, next)),
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(b) if b > 0 && b < 32 => ((1u64 << b) - 1) as u32,
                _ => u32::MAX,
            },
            Op::Call(f, args) => match self.funcs[*f as usize].name.as_str() {
                "dx.op.binary.i32" if args.len() == 3 => match self.int_k(args[0]).map(|k| k.1) {
                    Some(40) => self.known_umax(args[1], next).min(self.known_umax(args[2], next)),
                    Some(39) => self.known_umax(args[1], next).max(self.known_umax(args[2], next)),
                    _ => u32::MAX,
                },
                "dx.op.tertiary.i32" if args.len() == 4 => {
                    if self.int_k(args[0]).map(|k| k.1) == Some(52)
                        && let Some((_, w)) = self.int_k(args[1])
                    {
                        let w = (w & 31) as u32;
                        if w == 0 { 0 } else { (1u32 << w) - 1 }
                    } else {
                        u32::MAX
                    }
                }
                "dx.op.waveGetLaneIndex" => 63,
                "dx.op.flattenedThreadIdInGroup.i32" => 1023,
                "dx.op.unaryBits.i32" if args.len() == 2 => {
                    if self.int_k(args[0]).map(|k| k.1) == Some(31) {
                        32
                    } else {
                        u32::MAX
                    }
                }
                _ => u32::MAX,
            },
            _ => u32::MAX,
        }
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    (Bin::Sub | Bin::Xor, _, _) if a == b => Some(self.k(ty, bits, 0)),
                    // Power-of-two unsigned div/rem -> shift/mask (unlocks downstream folds).
                    (Bin::UDiv, _, Some(d)) if d > 1 && d.is_power_of_two() => {
                        let sh = self.k(ty, bits, u64::from(d.trailing_zeros()));
                        self.insts[i as usize].op = Op::Bin(Bin::LShr, a, sh);
                        *changed = true;
                        None
                    }
                    (Bin::URem, _, Some(d)) if d > 0 && d.is_power_of_two() => {
                        let m = self.k(ty, bits, d - 1);
                        self.insts[i as usize].op = Op::Bin(Bin::And, a, m);
                        *changed = true;
                        None
                    }
                    (Bin::And, _, Some(m)) if bits == 32 => {
                        let u = self.known_umax(a, 8);
                        let bm = if u == 0 { 0 } else { u32::MAX >> u.leading_zeros() };
                        if bm & !(m as u32) == 0 {
                            Some(a)
                        } else if let V::Inst(ai) = a {
                            match self.insts[ai as usize].op {
                                // `And(And(x, k1), k2) -> And(x, k1 & k2)`
                                Op::Bin(Bin::And, x, y) => {
                                    if let Some((_, k1)) = self.int_k(y) {
                                        let mk = self.k(ty, 32, k1 & m);
                                        self.insts[i as usize].op = Op::Bin(Bin::And, x, mk);
                                        *changed = true;
                                    } else if let Some((_, k1)) = self.int_k(x) {
                                        let mk = self.k(ty, 32, k1 & m);
                                        self.insts[i as usize].op = Op::Bin(Bin::And, y, mk);
                                        *changed = true;
                                    }
                                    None
                                }
                                // `And(Shl(x, s), m) -> Shl(x, s)` when `m` preserves all non-zero shifted bits.
                                Op::Bin(Bin::Shl, _, s) => {
                                    if let Some((_, sv)) = self.int_k(s)
                                        && sv < 32
                                        && ((u32::MAX << (sv as u32)) & !(m as u32)) == 0
                                    {
                                        Some(a)
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                    (Bin::And, Some(m), _) if bits == 32 => {
                        let u = self.known_umax(b, 8);
                        let bm = if u == 0 { 0 } else { u32::MAX >> u.leading_zeros() };
                        if bm & !(m as u32) == 0 {
                            Some(b)
                        } else if let V::Inst(bi) = b {
                            match self.insts[bi as usize].op {
                                Op::Bin(Bin::And, x, y) => {
                                    if let Some((_, k1)) = self.int_k(y) {
                                        let mk = self.k(ty, 32, k1 & m);
                                        self.insts[i as usize].op = Op::Bin(Bin::And, x, mk);
                                        *changed = true;
                                    } else if let Some((_, k1)) = self.int_k(x) {
                                        let mk = self.k(ty, 32, k1 & m);
                                        self.insts[i as usize].op = Op::Bin(Bin::And, y, mk);
                                        *changed = true;
                                    }
                                    None
                                }
                                Op::Bin(Bin::Shl, _, s) => {
                                    if let Some((_, sv)) = self.int_k(s)
                                        && sv < 32
                                        && ((u32::MAX << (sv as u32)) & !(m as u32)) == 0
                                    {
                                        Some(b)
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                    // Associative constant reassociation & exact modular cancellation.
                    (Bin::Add, _, Some(k2)) => {
                        if let V::Inst(ai) = a {
                            match self.insts[ai as usize].op {
                                Op::Bin(Bin::Add, x, y) => {
                                    if let Some((_, k1)) = self.int_k(y) {
                                        let sum = k1.wrapping_add(k2) & all;
                                        if sum == 0 {
                                            return Some(x);
                                        }
                                        let kv = self.k(ty, bits, sum);
                                        self.insts[i as usize].op = Op::Bin(Bin::Add, x, kv);
                                        *changed = true;
                                    } else if let Some((_, k1)) = self.int_k(x) {
                                        let sum = k1.wrapping_add(k2) & all;
                                        if sum == 0 {
                                            return Some(y);
                                        }
                                        let kv = self.k(ty, bits, sum);
                                        self.insts[i as usize].op = Op::Bin(Bin::Add, y, kv);
                                        *changed = true;
                                    }
                                }
                                Op::Bin(Bin::Sub, x, y) if y == b => return Some(x),
                                Op::Bin(Bin::Sub, x, y) => {
                                    if let Some((_, k1)) = self.int_k(y) {
                                        let diff = k2.wrapping_sub(k1) & all;
                                        if diff == 0 {
                                            return Some(x);
                                        }
                                        let kv = self.k(ty, bits, diff);
                                        self.insts[i as usize].op = Op::Bin(Bin::Add, x, kv);
                                        *changed = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        None
                    }
                    (Bin::Add, Some(k2), _) => {
                        if let V::Inst(bi) = b {
                            match self.insts[bi as usize].op {
                                Op::Bin(Bin::Add, x, y) => {
                                    if let Some((_, k1)) = self.int_k(y) {
                                        let sum = k1.wrapping_add(k2) & all;
                                        if sum == 0 {
                                            return Some(x);
                                        }
                                        let kv = self.k(ty, bits, sum);
                                        self.insts[i as usize].op = Op::Bin(Bin::Add, x, kv);
                                        *changed = true;
                                    } else if let Some((_, k1)) = self.int_k(x) {
                                        let sum = k1.wrapping_add(k2) & all;
                                        if sum == 0 {
                                            return Some(y);
                                        }
                                        let kv = self.k(ty, bits, sum);
                                        self.insts[i as usize].op = Op::Bin(Bin::Add, y, kv);
                                        *changed = true;
                                    }
                                }
                                Op::Bin(Bin::Sub, x, y) if y == a => return Some(x),
                                _ => {}
                            }
                        }
                        None
                    }
                    (Bin::Add, None, None) => {
                        if let V::Inst(ai) = a
                            && let Op::Bin(Bin::Sub, x, y) = self.insts[ai as usize].op
                            && y == b
                        {
                            return Some(x);
                        }
                        if let V::Inst(bi) = b
                            && let Op::Bin(Bin::Sub, x, y) = self.insts[bi as usize].op
                            && y == a
                        {
                            return Some(x);
                        }
                        None
                    }
                    (Bin::Sub, _, _) => {
                        if let V::Inst(ai) = a
                            && let Op::Bin(Bin::Add, x, y) = self.insts[ai as usize].op
                        {
                            if y == b {
                                return Some(x);
                            }
                            if x == b {
                                return Some(y);
                            }
                            if let Some(k2) = kb {
                                if let Some((_, k1)) = self.int_k(y) {
                                    let diff = k1.wrapping_sub(k2) & all;
                                    if diff == 0 {
                                        return Some(x);
                                    }
                                    let kv = self.k(ty, bits, diff);
                                    self.insts[i as usize].op = Op::Bin(Bin::Add, x, kv);
                                    *changed = true;
                                } else if let Some((_, k1)) = self.int_k(x) {
                                    let diff = k1.wrapping_sub(k2) & all;
                                    if diff == 0 {
                                        return Some(y);
                                    }
                                    let kv = self.k(ty, bits, diff);
                                    self.insts[i as usize].op = Op::Bin(Bin::Add, y, kv);
                                    *changed = true;
                                }
                            }
                        }
                        None
                    }
                    (Bin::Xor, _, _) => {
                        if let V::Inst(ai) = a
                            && let Op::Bin(Bin::Xor, x, y) = self.insts[ai as usize].op
                        {
                            if y == b {
                                return Some(x);
                            }
                            if x == b {
                                return Some(y);
                            }
                        }
                        if let V::Inst(bi) = b
                            && let Op::Bin(Bin::Xor, x, y) = self.insts[bi as usize].op
                        {
                            if y == a {
                                return Some(x);
                            }
                            if x == a {
                                return Some(y);
                            }
                        }
                        None
                    }
                    (Bin::Shl, _, Some(k2)) if k2 < u64::from(bits) => {
                        if let V::Inst(ai) = a
                            && let Op::Bin(Bin::Shl, x, s1) = self.insts[ai as usize].op
                            && let Some((_, k1)) = self.int_k(s1)
                            && k1 < u64::from(bits)
                        {
                            let s = k1 + k2;
                            if s >= u64::from(bits) {
                                return Some(self.k(ty, bits, 0));
                            }
                            let sv = self.k(ty, bits, s);
                            self.insts[i as usize].op = Op::Bin(Bin::Shl, x, sv);
                            *changed = true;
                        }
                        None
                    }
                    (Bin::LShr, _, Some(k2)) if k2 < u64::from(bits) => {
                        if let V::Inst(ai) = a {
                            match self.insts[ai as usize].op {
                                Op::Bin(Bin::LShr, x, s1) => {
                                    if let Some((_, k1)) = self.int_k(s1)
                                        && k1 < u64::from(bits)
                                    {
                                        let s = k1 + k2;
                                        if s >= u64::from(bits) {
                                            return Some(self.k(ty, bits, 0));
                                        }
                                        let sv = self.k(ty, bits, s);
                                        self.insts[i as usize].op = Op::Bin(Bin::LShr, x, sv);
                                        *changed = true;
                                    }
                                }
                                // `LShr(Shl(x, k), k) -> And(x, mask >> k)` (exact bitfield mask).
                                Op::Bin(Bin::Shl, x, s1) if bits == 32 => {
                                    if let Some((_, k1)) = self.int_k(s1)
                                        && k1 == k2
                                    {
                                        let m = self.k(ty, 32, u64::from(u32::MAX >> (k2 as u32)));
                                        self.insts[i as usize].op = Op::Bin(Bin::And, x, m);
                                        *changed = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                if let (V::Const(x), V::Const(y)) = (a, b)
                    && let (Const::Float(x), Const::Float(y)) =
                        (&self.consts[x as usize].1, &self.consts[y as usize].1)
                {
                    let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                    let unordered = x.is_nan() || y.is_nan();
                    // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                    // or unordered.
                    let holds = if unordered {
                        p & 8 != 0
                    } else {
                        (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                    };
                    return Some(self.bool(holds));
                }
                // `fcmp oeq x, 0.0` is provably false whenever `x` is finite and normal non-zero.
                if p == pred::OEQ {
                    if self.float_k(b) == Some(0.0) && self.bounded_nonzero(a, 8) {
                        return Some(self.bool(false));
                    }
                    if self.float_k(a) == Some(0.0) && self.bounded_nonzero(b, 8) {
                        return Some(self.bool(false));
                    }
                }
                None
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                // `Cmp(NE, Select(c, 1, 0), 0) -> c` and `Cmp(EQ, Select(c, 0, 1), 0) -> c`
                // (eliminates `v_cndmask_b32` bool -> i32 -> bool round-trips).
                if matches!(p, pred::NE | pred::EQ)
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Select(cond, st, sf) = self.insts[z as usize].op
                    && self.type_of(cond) == ty
                {
                    let kt = self.int_k(st).map(|k| k.1);
                    let kf = self.int_k(sf).map(|k| k.1);
                    if p == pred::NE && kt.is_some_and(|v| v != 0) && kf == Some(0) {
                        return Some(cond);
                    }
                    if p == pred::EQ && kt == Some(0) && kf.is_some_and(|v| v != 0) {
                        return Some(cond);
                    }
                }
                // `icmp ne (lshr i32 x, 31), 0 -> icmp slt i32 x, 0` (and `eq -> sge`):
                // eliminates the shift on every sign-bit test (heap slot tag checks, etc.).
                if matches!(p, pred::NE | pred::EQ)
                    && self.int_k(b) == Some((32, 0))
                    && let V::Inst(si) = a
                    && let Op::Bin(Bin::LShr, x, sh) = self.insts[si as usize].op
                    && self.int_k(sh) == Some((32, 31))
                {
                    let new_p = if p == pred::NE { pred::SLT } else { pred::SGE };
                    self.insts[i as usize].op = Op::Cmp(new_p, x, b);
                    *changed = true;
                    return None;
                }
                // Unsigned range comparisons provably decided by `known_umax`.
                if let Some((32, k)) = self.int_k(b) {
                    let u = self.known_umax(a, 8);
                    let k = k as u32;
                    match p {
                        pred::IULT if u < k => return Some(self.bool(true)),
                        pred::IULE if u <= k => return Some(self.bool(true)),
                        pred::IUGT if u <= k => return Some(self.bool(false)),
                        pred::IUGE if u < k => return Some(self.bool(false)),
                        _ => {}
                    }
                }
                None
            }
            Op::Select(mut c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // `Select(Xor(cond, true), t, f) -> Select(cond, f, t)`:
                // eliminates an explicit `xor i1` inversion before the select.
                let mut inner = false;
                if let V::Inst(x) = c
                    && let Op::Bin(Bin::Xor, a, b) = self.insts[x as usize].op
                {
                    if self.int_k(b) == Some((1, 1)) {
                        c = a;
                        std::mem::swap(&mut t, &mut f);
                        inner = true;
                    } else if self.int_k(a) == Some((1, 1)) {
                        c = b;
                        std::mem::swap(&mut t, &mut f);
                        inner = true;
                    }
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1)
                    && self.int_k(t).is_some_and(|k| k.1 == 1)
                    && self.int_k(f).is_some_and(|k| k.1 == 0)
                {
                    return Some(c);
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        let to_half = matches!(self.types[ty.0 as usize], TypeDef::Half);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            Const::Int(bits) if to_half && self.int_bits(from) == Some(16) => {
                                Some(self.f16(bits as u16))
                            }
                            Const::Half(bits) if self.int_bits(ty) == Some(16) => {
                                Some(self.int_const(ty, i64::from(bits as i16)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        // Narrow `trunc i64 (...) to i32` when high 32 bits are irrelevant
                        // (eliminates dead 64-bit address/shift chains and frees 2x VGPRs).
                        if op == Cast::Trunc
                            && to == 32
                            && self.int_bits(from) == Some(64)
                            && let V::Inst(xi) = x
                        {
                            let low32_of = |v: V| -> Option<V> {
                                if let Some((64, _)) = self.int_k(v) {
                                    return Some(V::Const(u32::MAX)); // sentinel handled below
                                }
                                let V::Inst(vi) = v else { return None };
                                match self.insts[vi as usize].op {
                                    Op::Cast(Cast::ZExt | Cast::SExt, z)
                                        if self.int_bits(self.type_of(z)) == Some(32) =>
                                    {
                                        Some(z)
                                    }
                                    _ => None,
                                }
                            };
                            let is_high32_only = |v: V| -> bool {
                                if let Some((64, k)) = self.int_k(v) {
                                    return (k as u32) == 0;
                                }
                                let V::Inst(vi) = v else { return false };
                                matches!(
                                    self.insts[vi as usize].op,
                                    Op::Bin(Bin::Shl, _, s)
                                        if self.int_k(s).is_some_and(|(_, sv)| sv >= 32)
                                )
                            };
                            match self.insts[xi as usize].op {
                                Op::Bin(Bin::Shl, inner, s) => {
                                    if let Some((_, sv)) = self.int_k(s) {
                                        if sv >= 32 {
                                            return Some(self.k(ty, 32, 0));
                                        }
                                        // Unwrap `Or(ZExt(lo), Shl(_, >=32))` inside `Shl(_, sv)`.
                                        let lo_v = if let Some(z) = low32_of(inner)
                                            && z != V::Const(u32::MAX)
                                        {
                                            Some(z)
                                        } else if let V::Inst(ii) = inner
                                            && let Op::Bin(Bin::Or | Bin::Add | Bin::Xor, a, b) =
                                                self.insts[ii as usize].op
                                        {
                                            if is_high32_only(b) {
                                                low32_of(a).filter(|&z| z != V::Const(u32::MAX))
                                            } else if is_high32_only(a) {
                                                low32_of(b).filter(|&z| z != V::Const(u32::MAX))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        };
                                        if let Some(lo32) = lo_v {
                                            let sv32 = self.k(ty, 32, sv);
                                            self.insts[i as usize].op = Op::Bin(Bin::Shl, lo32, sv32);
                                            *changed = true;
                                            return None;
                                        }
                                    }
                                }
                                Op::Bin(Bin::Or | Bin::Add | Bin::Xor, a, b) => {
                                    if is_high32_only(b) {
                                        if let Some(lo32) = low32_of(a).filter(|&z| z != V::Const(u32::MAX)) {
                                            return Some(lo32);
                                        }
                                        self.insts[i as usize].op = Op::Cast(Cast::Trunc, a);
                                        *changed = true;
                                        return None;
                                    }
                                    if is_high32_only(a) {
                                        if let Some(lo32) = low32_of(b).filter(|&z| z != V::Const(u32::MAX)) {
                                            return Some(lo32);
                                        }
                                        self.insts[i as usize].op = Op::Cast(Cast::Trunc, b);
                                        *changed = true;
                                        return None;
                                    }
                                }
                                _ => {}
                            }
                        }
                        None
                    }
                    Cast::FpTrunc => {
                        // IEEE 754 `half -> float -> half` is bit-exact.
                        if let Some((Cast::FpExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    Cast::FpToUi if self.int_bits(ty) == Some(32) => {
                        let k = self.float_k(x)?;
                        if k.is_finite() && (0.0..=4_294_967_040.0).contains(&k) {
                            Some(self.k(ty, 32, u64::from(k as u32)))
                        } else {
                            None
                        }
                    }
                    Cast::FpToSi if self.int_bits(ty) == Some(32) => {
                        let k = self.float_k(x)?;
                        if k.is_finite() && (-2_147_483_648.0..=2_147_483_520.0).contains(&k) {
                            Some(self.k(ty, 32, (k as i32) as u32 as u64))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            }
            Op::Call(f, ref args) => {
                let name = self.funcs[f as usize].name.as_str();
                if name.starts_with("dx.op.waveReadLaneFirst.") {
                    // A constant is already uniform across every lane.
                    if let Some(&v @ V::Const(_)) = args.get(1) {
                        return Some(v);
                    }
                    // `WaveReadLaneFirst(WaveReadLaneFirst(x))` is redundant: the inner result is
                    // already uniform across all active lanes of every dominated block.
                    if let Some(&V::Inst(inner)) = args.get(1)
                        && let Op::Call(f2, _) = self.insts[inner as usize].op
                        && self.funcs[f2 as usize].name.starts_with("dx.op.waveReadLaneFirst.")
                    {
                        return Some(V::Inst(inner));
                    }
                } else if name == "dx.op.binary.i32" && args.len() == 3 {
                    let op = self.int_k(args[0]).map(|k| k.1);
                    let (a, b) = (args[1], args[2]);
                    if matches!(op, Some(37..=40)) {
                        if a == b {
                            return Some(a);
                        }
                        if let (Some((_, ka)), Some((_, kb))) = (self.int_k(a), self.int_k(b)) {
                            let (ua, ub) = (ka as u32, kb as u32);
                            let res = match op {
                                Some(37) => (ua as i32).max(ub as i32) as u32,
                                Some(38) => (ua as i32).min(ub as i32) as u32,
                                Some(39) => ua.max(ub),
                                _ => ua.min(ub),
                            };
                            return Some(self.k(ty, 32, u64::from(res)));
                        }
                        // Sound unsigned range elimination of redundant UMin/UMax clamps
                        // (e.g. `UMin(offset, 0x7FFFFFC0)` when offset is provably <= limit).
                        if op == Some(40) {
                            if let Some((_, kb)) = self.int_k(b)
                                && self.known_umax(a, 8) <= kb as u32
                            {
                                return Some(a);
                            }
                            if let Some((_, ka)) = self.int_k(a)
                                && self.known_umax(b, 8) <= ka as u32
                            {
                                return Some(b);
                            }
                        } else if op == Some(39) {
                            if let Some((_, kb)) = self.int_k(b)
                                && self.known_umax(a, 8) <= kb as u32
                            {
                                return Some(b);
                            }
                            if let Some((_, ka)) = self.int_k(a)
                                && self.known_umax(b, 8) <= ka as u32
                            {
                                return Some(a);
                            }
                        }
                    }
                } else if name == "dx.op.unary.i32" && args.len() == 2 {
                    if self.int_k(args[0]).map(|k| k.1) == Some(30)
                        && let Some((_, k)) = self.int_k(args[1])
                    {
                        return Some(self.k(ty, 32, u64::from((k as u32).reverse_bits())));
                    }
                } else if name == "dx.op.unaryBits.i32" && args.len() == 2 {
                    if self.int_k(args[0]).map(|k| k.1) == Some(31)
                        && let Some((_, k)) = self.int_k(args[1])
                    {
                        return Some(self.k(ty, 32, u64::from((k as u32).count_ones())));
                    }
                } else if name == "dx.op.unary.f32" && args.len() == 2 {
                    let op = self.int_k(args[0]).map(|k| k.1);
                    if let Some(k) = self.float_k(args[1])
                        && k.is_finite()
                    {
                        let r = match op {
                            Some(6) => Some(k.abs()),
                            Some(7) => Some(k.clamp(0.0, 1.0)),
                            Some(26) => Some(k.round_ties_even()),
                            Some(27) => Some(k.floor()),
                            Some(28) => Some(k.ceil()),
                            Some(29) => Some(k.trunc()),
                            _ => None,
                        };
                        if let Some(r) = r {
                            return Some(self.f32(r.to_bits()));
                        }
                    }
                    if matches!(op, Some(6 | 7))
                        && let V::Inst(xi) = args[1]
                        && let Op::Call(f2, ref a2) = self.insts[xi as usize].op
                        && self.funcs[f2 as usize].name == "dx.op.unary.f32"
                        && a2.len() == 2
                    {
                        let inner_op = self.int_k(a2[0]).map(|k| k.1);
                        // `Saturate(Saturate(x)) -> Saturate(x)`, `FAbs(FAbs(x)) -> FAbs(x)`,
                        // and `FAbs(Saturate(x)) -> Saturate(x)` (Saturate is always in [+0.0, 1.0]).
                        if inner_op == op || (op == Some(6) && inner_op == Some(7)) {
                            return Some(args[1]);
                        }
                    }
                } else if name == "dx.op.binary.f32" && args.len() == 3 {
                    let op = self.int_k(args[0]).map(|k| k.1);
                    // `FMax(x, x) -> x` and `FMin(x, x) -> x` (exact for all IEEE 754 values).
                    if matches!(op, Some(35 | 36)) {
                        if args[1] == args[2] {
                            return Some(args[1]);
                        }
                        if let (Some(ka), Some(kb)) = (self.float_k(args[1]), self.float_k(args[2]))
                            && !ka.is_nan()
                            && !kb.is_nan()
                        {
                            let r = if op == Some(35) { ka.max(kb) } else { ka.min(kb) };
                            return Some(self.f32(r.to_bits()));
                        }
                    }
                } else if name == "dx.op.tertiary.i32" && args.len() == 4 {
                    let op = self.int_k(args[0]).map(|k| k.1);
                    if matches!(op, Some(51 | 52)) {
                        let w = self.int_k(args[1]).map(|k| (k.1 & 31) as u32);
                        if w == Some(0) {
                            return Some(self.k(ty, 32, 0));
                        }
                        if let (Some(w), Some((_, off)), Some((_, val))) =
                            (w, self.int_k(args[2]), self.int_k(args[3]))
                        {
                            let off = (off & 31) as u32;
                            let val = val as u32;
                            let res = if op == Some(51) {
                                // DXIL Ibfe
                                if w + off < 32 {
                                    (((val << (32 - w - off)) as i32) >> (32 - w)) as u32
                                } else {
                                    ((val as i32) >> off) as u32
                                }
                            } else {
                                // DXIL Ubfe
                                if w + off < 32 {
                                    (val << (32 - w - off)) >> (32 - w)
                                } else {
                                    val >> off
                                }
                            };
                            return Some(self.k(ty, 32, u64::from(res)));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self) -> bool {
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            let Op::Call(f, _) = &self.insts[i as usize].op else {
                return false;
            };
            let name = self.funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            name.starts_with("bufferStore") || name.starts_with("rawBufferStore") || name.starts_with("atomic")
        })
    }

    /// Whether `i` reads one of the host's own read-only descriptor tables
    /// (`SLOT_TABLES`, `SLOT_SHIFTS`, `SLOT_STRIDES`).
    fn host_table_read(&self, i: u32) -> bool {
        let call = |v: V, name: &str| -> Option<&[V]> {
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (self.funcs[*f as usize].name == name).then_some(&args[..])
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        let name = self.funcs[*f as usize].name.as_str();
        let name = name.strip_prefix("dx.op.").unwrap_or(name);
        if !(name.starts_with("rawBufferLoad") || name.starts_with("bufferLoad")) {
            return false;
        }
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, "dx.op.annotateHandle")?;
            let made = call(*annotated.get(1)?, "dx.op.createHandleFromBinding")?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_TABLES, SLOT_SHIFTS, SLOT_STRIDES].map(u64::from);
            Some(tables.contains(&field(0)?) && field(2)? == u64::from(ROOT_CBV_SPACE) && field(3)? == 0)
        };
        binding().unwrap_or(false)
    }

    /// [`FIXED`]: whether `i` reads a buffer the program cannot change:
    /// any buffer read where the program stores to none (`every`), else a
    /// read of one of the host's own tables, which no view of the title's
    /// lies in.
    fn fixed_read(&self, i: u32, every: bool) -> bool {
        let Op::Call(f, _) = &self.insts[i as usize].op else {
            return false;
        };
        let name = self.funcs[*f as usize].name.as_str();
        let name = name.strip_prefix("dx.op.").unwrap_or(name);
        if !(name.starts_with("rawBufferLoad") || name.starts_with("bufferLoad")) {
            return false;
        }
        every || self.host_table_read(i)
    }

    /// Whether value `v` is provably wave-uniform (identical across all active lanes of a wave).
    fn is_wave_uniform(&self, v: V, every_fixed: bool, memo: &mut [Option<bool>], depth: u32) -> bool {
        let V::Inst(i) = v else {
            return true;
        };
        if let Some(res) = memo[i as usize] {
            return res;
        }
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        // Break cycles conservatively.
        memo[i as usize] = Some(false);
        let res = match &self.insts[i as usize].op {
            Op::Bin(_, a, b) | Op::Cmp(_, a, b) => {
                self.is_wave_uniform(*a, every_fixed, memo, depth)
                    && self.is_wave_uniform(*b, every_fixed, memo, depth)
            }
            Op::Cast(_, a) | Op::Extract(a, _) => self.is_wave_uniform(*a, every_fixed, memo, depth),
            Op::Select(c, t, f) => {
                self.is_wave_uniform(*c, every_fixed, memo, depth)
                    && self.is_wave_uniform(*t, every_fixed, memo, depth)
                    && self.is_wave_uniform(*f, every_fixed, memo, depth)
            }
            Op::Gep(_, p, idx) => {
                self.is_wave_uniform(*p, every_fixed, memo, depth)
                    && idx.iter().all(|&x| self.is_wave_uniform(x, every_fixed, memo, depth))
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("waveReadLaneFirst.") || name == "groupId" {
                    true
                } else if name.starts_with("cbufferLoadLegacy.")
                    || name == "createHandleFromBinding"
                    || name == "createHandleFromHeap"
                    || name == "annotateHandle"
                    || name.starts_with("binary.")
                    || name.starts_with("unary.")
                    || name.starts_with("unaryBits.")
                    || name.starts_with("tertiary.")
                    || name == "legacyF16ToF32"
                    || name == "legacyF32ToF16"
                {
                    args.iter().all(|&a| self.is_wave_uniform(a, every_fixed, memo, depth))
                } else if self.fixed_read(i, every_fixed) {
                    args.iter().all(|&a| self.is_wave_uniform(a, every_fixed, memo, depth))
                } else {
                    false
                }
            }
            _ => false,
        };
        memo[i as usize] = Some(res);
        res
    }

    fn is_wave_read_first(&self, i: u32) -> Option<V> {
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return None;
        };
        if self.funcs[*f as usize].name.starts_with("dx.op.waveReadLaneFirst.") {
            args.get(1).copied()
        } else {
            None
        }
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, inst.flags, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => Key::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            // Keep getDimensions in place: AMD's compiler can crash when CSE hoists it across blocks.
            Op::Call(f, _) if self.funcs[*f as usize].name == "dx.op.getDimensions" => return None,
            Op::Call(f, args) => Key::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`FIXED`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let fixed = (passes & FIXED != 0).then(|| !self.stores_to_buffers());
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known: HashMap<Key, V> = HashMap::new();
        // The reads of the block being walked since its last store.
        let mut read: HashMap<Key, V> = HashMap::new();
        // Wave/lane operations of the block being walked since its last discard.
        let mut lanes: HashMap<Key, V> = HashMap::new();
        let every_fixed = fixed.unwrap_or(false);
        let mut uniform_memo: Vec<Option<bool>> = vec![None; self.insts.len()];
        let mut facts = Facts::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(Vec<Key>, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(keys, learned) => {
                    for k in keys {
                        known.remove(&k);
                    }
                    for v in learned.bits {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let mut added = Vec::new();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
                Some(true) => yes,
                Some(false) => no,
                None => v,
            };
            read.clear();
            lanes.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = incoming
                        .iter()
                        .map(|&(v, from)| (from, resolve(&repl, v)))
                        .collect();
                    key.sort();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                let unchanging = match class {
                    Effect::Pure => passes & REUSE != 0,
                    Effect::Reads => fixed.is_some_and(|every| self.fixed_read(i, every)),
                    Effect::Lanes if passes & REUSE != 0 => {
                        self.is_wave_read_first(i).is_some_and(|arg| {
                            self.is_wave_uniform(arg, every_fixed, &mut uniform_memo, 16)
                        })
                    }
                    _ => false,
                };
                if unchanging && let Some(key) = self.key(i) {
                    if let Some(&first) = known.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    known.insert(key.clone(), V::Inst(i));
                    added.push(key);
                }
                // Reads of memory (until a store/barrier) and wave operations (until a discard):
                // reuse the block's own earlier one.
                if passes & LOADS != 0 && let Some(key) = self.key(i) {
                    match class {
                        Effect::Reads => {
                            if let Some(&first) = read.get(&key) {
                                repl[i as usize] = Some(first);
                                changed = true;
                                continue;
                            }
                            read.insert(key, V::Inst(i));
                        }
                        Effect::Lanes => {
                            if let Some(&first) = lanes.get(&key) {
                                repl[i as usize] = Some(first);
                                changed = true;
                                continue;
                            }
                            lanes.insert(key, V::Inst(i));
                        }
                        _ => {}
                    }
                }
                if class == Effect::Writes {
                    read.clear();
                    if let Op::Call(f, _) = self.insts[i as usize].op
                        && self.funcs[f as usize].name == "dx.op.discard"
                    {
                        lanes.clear();
                    }
                }
                kept.push(i);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(added, learned));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// The bits of a 32-bit float constant, given directly or as a bitcast of an i32 constant.
    pub(crate) fn float_k(&self, v: V) -> Option<f32> {
        let (v, cast) = match v {
            V::Inst(i) => match self.insts[i as usize].op {
                Op::Cast(Cast::Bitcast, x) => (x, true),
                _ => return None,
            },
            _ => (v, false),
        };
        let V::Const(i) = v else { return None };
        match &self.consts[i as usize].1 {
            Const::Float(bits) if !cast => Some(f32::from_bits(*bits)),
            Const::Int(_) if cast => {
                let (bits, x) = self.int_k(v)?;
                (bits == 32).then_some(f32::from_bits(x as u32))
            }
            _ => None,
        }
    }

    fn strip(&self, mut v: V) -> V {
        for _ in 0..8 {
            let V::Inst(i) = v else { break };
            match self.insts[i as usize].op {
                Op::Cast(Cast::Bitcast, x) => match x {
                    V::Inst(j) => match self.insts[j as usize].op {
                        Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => v = y,
                        _ => break,
                    },
                    _ => break,
                },
                _ => break,
            }
        }
        v
    }

    /// For a float provably finite (never Inf/NaN): a power of two its magnitude does not pass.
    pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
        self.bounded_in(v, depth)
    }

    /// Sound finite bound on a 32-bit integer value that holds raw IEEE-754 float bits
    /// (produced by VGPR register selects, bitcasts, or `WaveReadLaneFirst.i32`).
    fn bounded_bits(&self, x: V, depth: u32) -> Option<f32> {
        if let Some((32, bits)) = self.int_k(x) {
            let k = f32::from_bits(bits as u32);
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(j) = x else { return None };
        let depth = depth.checked_sub(1)?;
        match &self.insts[j as usize].op {
            Op::Cast(Cast::Bitcast, y)
                if matches!(self.types[self.type_of(*y).0 as usize], TypeDef::Float) =>
            {
                self.bounded_in(*y, depth)
            }
            Op::Select(_, a, b) => Some(self.bounded_bits(*a, depth)?.max(self.bounded_bits(*b, depth)?)),
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.waveReadLaneFirst.i32"
                    && args.len() >= 2 =>
            {
                self.bounded_bits(args[1], depth)
            }
            _ => None,
        }
    }

    /// Strictly positive normal lower bound `lo >= 1e-30` such that `v` is mathematically
    /// guaranteed never `NaN` and `v >= lo > 0.0` (possibly `+Inf`, which is finite under
    /// `1.0 / v` and `Rsqrt(v)`). Used to prove guarded `1 / FMax(eps, x)` and `Rsqrt(FMax(eps, x))`
    /// are 100% finite.
    fn exact_pos_lower_bound(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(k) = self.float_k(v) {
            return (k.is_finite() && k >= 1e-30).then_some(k);
        }
        let V::Inst(i) = self.strip(v) else { return None };
        let depth = depth.checked_sub(1)?;
        match &self.insts[i as usize].op {
            Op::Cast(Cast::Bitcast, x) => self.exact_pos_lower_bound_bits(*x, depth),
            Op::Select(_, a, b) => Some(
                self.exact_pos_lower_bound(*a, depth)?
                    .min(self.exact_pos_lower_bound(*b, depth)?),
            ),
            Op::Bin(Bin::Add, a, b) => {
                if let Some(la) = self.exact_pos_lower_bound(*a, depth)
                    && self.exact_nonneg(*b, depth)
                {
                    return Some(la);
                }
                if let Some(lb) = self.exact_pos_lower_bound(*b, depth)
                    && self.exact_nonneg(*a, depth)
                {
                    return Some(lb);
                }
                None
            }
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    // DXIL FMax is maxNum: FMax(pos, x) >= pos > 0 even for x = NaN/-Inf/+Inf.
                    (35, [a, b]) => match (
                        self.exact_pos_lower_bound(*a, depth),
                        self.exact_pos_lower_bound(*b, depth),
                    ) {
                        (Some(la), Some(lb)) => Some(la.max(lb)),
                        (Some(la), None) => Some(la),
                        (None, Some(lb)) => Some(lb),
                        (None, None) => None,
                    },
                    (36, [a, b]) => Some(
                        self.exact_pos_lower_bound(*a, depth)?
                            .min(self.exact_pos_lower_bound(*b, depth)?),
                    ),
                    // FMad(a, b, c) with c >= lo > 0 and finite non-negative a*b.
                    (46, [a, b, c]) => {
                        let lc = self.exact_pos_lower_bound(*c, depth)?;
                        let sq_ok = self.strip(*a) == self.strip(*b)
                            && self.bounded_in(*a, depth).is_some_and(|e| e * 2.0 < 126.0);
                        let nn_ok = self.exact_nonneg(*a, depth)
                            && self.exact_nonneg(*b, depth)
                            && self
                                .bounded_in(*a, depth)
                                .zip(self.bounded_in(*b, depth))
                                .is_some_and(|(ea, eb)| ea + eb < 126.0);
                        (sq_ok || nn_ok).then_some(lc)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn exact_pos_lower_bound_bits(&self, x: V, depth: u32) -> Option<f32> {
        if let Some((32, bits)) = self.int_k(x) {
            let k = f32::from_bits(bits as u32);
            return (k.is_finite() && k >= 1e-30).then_some(k);
        }
        let V::Inst(j) = x else { return None };
        let depth = depth.checked_sub(1)?;
        match &self.insts[j as usize].op {
            Op::Cast(Cast::Bitcast, y)
                if matches!(self.types[self.type_of(*y).0 as usize], TypeDef::Float) =>
            {
                self.exact_pos_lower_bound(*y, depth)
            }
            Op::Select(_, a, b) => Some(
                self.exact_pos_lower_bound_bits(*a, depth)?
                    .min(self.exact_pos_lower_bound_bits(*b, depth)?),
            ),
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.waveReadLaneFirst.i32"
                    && args.len() >= 2 =>
            {
                self.exact_pos_lower_bound_bits(args[1], depth)
            }
            _ => None,
        }
    }

    /// Whether `v` is provably finite AND normal non-zero (`|v| >= 1e-30`, never zero even under
    /// FTZ). For `legacy_mul(a, b)`, if either operand satisfies this, `0 * Inf/NaN` is impossible.
    pub(crate) fn bounded_nonzero(&self, v: V, depth: u32) -> bool {
        if let Some(k) = self.float_k(v) {
            return k.is_finite() && k.abs() >= 1e-30;
        }
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        let V::Inst(i) = self.strip(v) else { return false };
        match &self.insts[i as usize].op {
            Op::Cast(Cast::Bitcast, x) => self.bounded_nonzero_bits(*x, depth),
            Op::Select(_, a, b) => {
                self.bounded_nonzero(*a, depth) && self.bounded_nonzero(*b, depth)
            }
            _ => self.exact_pos_lower_bound(v, depth).is_some() && self.bounded_in(v, depth).is_some(),
        }
    }

    fn bounded_nonzero_bits(&self, x: V, depth: u32) -> bool {
        if let Some((32, bits)) = self.int_k(x) {
            let k = f32::from_bits(bits as u32);
            return k.is_finite() && k.abs() >= 1e-30;
        }
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        let V::Inst(j) = x else { return false };
        match &self.insts[j as usize].op {
            Op::Cast(Cast::Bitcast, y)
                if matches!(self.types[self.type_of(*y).0 as usize], TypeDef::Float) =>
            {
                self.bounded_nonzero(*y, depth)
            }
            Op::Select(_, a, b) => {
                self.bounded_nonzero_bits(*a, depth) && self.bounded_nonzero_bits(*b, depth)
            }
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.waveReadLaneFirst.i32"
                    && args.len() >= 2 =>
            {
                self.bounded_nonzero_bits(args[1], depth)
            }
            _ => false,
        }
    }

    fn bounded_in(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(k) = self.float_k(v) {
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let depth = depth.checked_sub(1)?;
        let of = |v: V| self.bounded_in(v, depth);
        let held = |b: f32| (b < 126.0).then_some(b);
        match &self.insts[i as usize].op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => Some(32.0),
            Op::Cast(Cast::Bitcast, x) => self.bounded_bits(*x, depth),
            Op::Bin(Bin::Mul, a, b) => held(of(*a)? + of(*b)?),
            Op::Bin(Bin::Add | Bin::Sub, a, b) => held(of(*a)?.max(of(*b)?) + 1.0),
            Op::Bin(Bin::SDiv | Bin::UDiv, a, b) => {
                let ea = of(*a)?;
                if let Some(k) = self.float_k(*b).filter(|k| k.is_finite() && *k != 0.0) {
                    held(ea - k.abs().log2().floor() + 1.0)
                } else if let Some(lo) = self.exact_pos_lower_bound(*b, depth) {
                    held(ea - lo.log2().floor() + 1.0)
                } else {
                    None
                }
            }
            Op::Select(_, a, b) => Some(of(*a)?.max(of(*b)?)),
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    (7, [_]) => Some(0.0),
                    (6, [x]) => of(*x),
                    (22 | 12 | 13, [x]) => of(*x).map(|_| 0.0),
                    (21, [x]) => of(*x).and_then(|e| (e <= 6.0).then(|| 2.0f32.powf(e).ceil().max(0.0))),
                    (24, [x]) => {
                        let e = of(*x)?;
                        self.exact_nonneg(*x, depth).then(|| (e * 0.5).ceil())
                    }
                    // Rsqrt(x) is 100% finite whenever x >= lo > 0 (including x = +Inf -> 0.0).
                    (25, [x]) => {
                        let lo = self.exact_pos_lower_bound(*x, depth)?;
                        held((-0.5 * lo.log2()).ceil().max(0.0))
                    }
                    (26..=29, [x]) => held(of(*x)? + 1.0),
                    (35 | 36, [a, b]) => match (of(*a), of(*b)) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        (ba, bb) => {
                            // `FMax(lo, FMin(hi, x))` / `FMin(hi, FMax(lo, x))` with bounded
                            // `lo` and `hi` clamps arbitrary `x` (including Inf/NaN) to `[lo, hi]`.
                            let other = if code == 35 { 36 } else { 35 };
                            let (inner, k_bound) = match (ba, bb) {
                                (Some(kb), None) => (*b, kb),
                                (None, Some(kb)) => (*a, kb),
                                _ => return None,
                            };
                            let V::Inst(j) = self.strip(inner) else { return None };
                            let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                            let (_, inner_code) = self.int_k(*inner.first()?)?;
                            if inner_code != other || inner.len() != 3 {
                                return None;
                            }
                            let low_b = of(inner[1]).or_else(|| of(inner[2]))?;
                            Some(k_bound.max(low_b))
                        }
                    },
                    (46, [a, b, c]) => held((of(*a)? + of(*b)?).max(of(*c)?) + 1.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn exact_nonneg(&self, v: V, depth: u32) -> bool {
        if let Some(k) = self.float_k(v) {
            return k.is_finite() && k >= 0.0;
        }
        let Some(depth) = depth.checked_sub(1) else { return false };
        let V::Inst(i) = self.strip(v) else { return false };
        let inst = &self.insts[i as usize];
        let float = matches!(self.types[inst.ty.0 as usize], TypeDef::Float);
        match &inst.op {
            Op::Cast(Cast::UiToFp, _) => true,
            Op::Bin(Bin::Add, a, b) if float => self.exact_nonneg(*a, depth) && self.exact_nonneg(*b, depth),
            Op::Bin(Bin::Mul, a, b) if float => {
                (self.strip(*a) == self.strip(*b) && self.bounded_in(*a, depth).is_some())
                    || (self.exact_nonneg(*a, depth) && self.exact_nonneg(*b, depth))
            }
            Op::Select(_, a, b) if float => self.exact_nonneg(*a, depth) && self.exact_nonneg(*b, depth),
            Op::Call(_, args) => {
                let Some((_, code)) = args.first().and_then(|a| self.int_k(*a)) else { return false };
                match (code, &args[1..]) {
                    (7, [_]) => true,
                    (6 | 22, [x]) => self.bounded_in(*x, depth).is_some(),
                    (21, [x]) => self.bounded_in(*x, depth).is_some_and(|e| e <= 6.0),
                    (24, [x]) => self.bounded_in(*x, depth).is_some() && self.exact_nonneg(*x, depth),
                    (35, [a, b]) => {
                        (self.exact_nonneg(*a, depth) && self.bounded_in(*b, depth).is_some())
                            || (self.exact_nonneg(*b, depth) && self.bounded_in(*a, depth).is_some())
                    }
                    (36, [a, b]) => self.exact_nonneg(*a, depth) && self.exact_nonneg(*b, depth),
                    (46, [a, b, c]) => {
                        self.exact_nonneg(*c, depth)
                            && ((self.strip(*a) == self.strip(*b) && self.bounded_in(*a, depth).is_some())
                                || (self.exact_nonneg(*a, depth) && self.exact_nonneg(*b, depth)))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Whether `v` is guaranteed strictly positive (`> 0.0`, never `0.0` or negative or NaN),
    /// such as `FMax(1e-6, x)` or `dot(v, v) + 1e-6`.
    fn is_strictly_positive(&self, v: V, depth: u32) -> bool {
        if let Some(k) = self.float_k(v) {
            return k.is_finite() && k > 0.0;
        }
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        let V::Inst(i) = self.strip(v) else { return false };
        let inst = &self.insts[i as usize];
        if !matches!(self.types[inst.ty.0 as usize], TypeDef::Float) {
            return false;
        }
        match &inst.op {
            Op::Bin(Bin::Add, a, b) => {
                (self.is_strictly_positive(*a, depth) && self.is_nonneg_taintfree(*b, depth))
                    || (self.is_strictly_positive(*b, depth) && self.is_nonneg_taintfree(*a, depth))
            }
            Op::Bin(Bin::Mul, a, b) => {
                self.is_strictly_positive(*a, depth) && self.is_strictly_positive(*b, depth)
            }
            Op::Select(_, a, b) => {
                self.is_strictly_positive(*a, depth) && self.is_strictly_positive(*b, depth)
            }
            Op::Call(_, args) => {
                let Some((_, code)) = args.first().and_then(|a| self.int_k(*a)) else {
                    return false;
                };
                match (code, &args[1..]) {
                    // FMax(pos_const, x) >= pos_const > 0 (even when x is NaN/neg on DXIL).
                    (35, [a, b]) => {
                        self.is_strictly_positive(*a, depth) || self.is_strictly_positive(*b, depth)
                    }
                    (36, [a, b]) => {
                        self.is_strictly_positive(*a, depth) && self.is_strictly_positive(*b, depth)
                    }
                    (46, [a, b, c]) => {
                        // FMad(x, x, pos) or FMad(nonneg, nonneg, pos)
                        self.is_strictly_positive(*c, depth)
                            && (self.strip(*a) == self.strip(*b)
                                || (self.is_nonneg_taintfree(*a, depth)
                                    && self.is_nonneg_taintfree(*b, depth)))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Whether `v` is non-negative (`>= 0.0`, never negative) under taint-free data assumptions.
    fn is_nonneg_taintfree(&self, v: V, depth: u32) -> bool {
        if let Some(k) = self.float_k(v) {
            return k.is_finite() && k >= 0.0;
        }
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        let V::Inst(i) = self.strip(v) else { return false };
        let inst = &self.insts[i as usize];
        if !matches!(self.types[inst.ty.0 as usize], TypeDef::Float) {
            return false;
        }
        match &inst.op {
            Op::Cast(Cast::UiToFp, _) => true,
            Op::Bin(Bin::Add, a, b) => {
                self.is_nonneg_taintfree(*a, depth) && self.is_nonneg_taintfree(*b, depth)
            }
            Op::Bin(Bin::Mul, a, b) => {
                self.strip(*a) == self.strip(*b)
                    || (self.is_nonneg_taintfree(*a, depth) && self.is_nonneg_taintfree(*b, depth))
            }
            Op::Select(_, a, b) => {
                self.is_nonneg_taintfree(*a, depth) && self.is_nonneg_taintfree(*b, depth)
            }
            Op::Call(_, args) => {
                let Some((_, code)) = args.first().and_then(|a| self.int_k(*a)) else {
                    return false;
                };
                match (code, &args[1..]) {
                    (6 | 7 | 22, [_]) => true, // FAbs, Saturate, Frc
                    (24 | 25, [x]) => self.is_nonneg_taintfree(*x, depth),
                    (35, [a, b]) => {
                        self.is_nonneg_taintfree(*a, depth) || self.is_nonneg_taintfree(*b, depth)
                    }
                    (36, [a, b]) => {
                        self.is_nonneg_taintfree(*a, depth) && self.is_nonneg_taintfree(*b, depth)
                    }
                    (46, [a, b, c]) => {
                        self.is_nonneg_taintfree(*c, depth)
                            && (self.strip(*a) == self.strip(*b)
                                || (self.is_nonneg_taintfree(*a, depth)
                                    && self.is_nonneg_taintfree(*b, depth)))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Returns `true` if `v` may be Inf or NaN because its expression ancestry touches a
    /// potentially non-finite op (`div`, `rcp`, `rsq`, `log`, `sqrt`, `exp`) or a loop `phi`.
    /// Normal data loads (`rawBufferLoad`, `bufferLoad`, `textureLoad`, `sample*`, `cbufferLoad`,
    /// `loadInput`, `legacyF16ToF32`) and guarded math (`1/FMax(eps, x)`, `Rsqrt(FMax(eps, x))`,
    /// `Sqrt(FMax(0, x))`) return `false`.
    pub(crate) fn may_be_nonfinite(&self, v: V, depth: u32) -> bool {
        if let Some(k) = self.float_k(v) {
            return !k.is_finite();
        }
        let V::Inst(i) = v else { return false };
        let Some(depth) = depth.checked_sub(1) else {
            return true;
        };
        if self.bounded_in(v, 4).is_some() {
            return false;
        }
        match &self.insts[i as usize].op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => false,
            Op::Cast(Cast::Bitcast, x) => match *x {
                V::Inst(j) => match self.insts[j as usize].op {
                    Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => {
                        self.may_be_nonfinite(y, depth)
                    }
                    Op::Select(_, a, b) => {
                        let ok = |u: V| {
                            self.int_k(u)
                                .filter(|&(bits, _)| bits == 32)
                                .is_some_and(|(_, x)| f32::from_bits(x as u32).is_finite())
                        };
                        !(ok(a) && ok(b))
                    }
                    Op::Extract(src, _) => self.may_be_nonfinite(src, depth),
                    _ => true,
                },
                _ => true,
            },
            Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, a, b) => {
                self.may_be_nonfinite(*a, depth) || self.may_be_nonfinite(*b, depth)
            }
            Op::Bin(Bin::SDiv | Bin::UDiv, a, b) => {
                if self.float_k(*b).is_some_and(|k| k.is_finite() && k != 0.0)
                    || self.is_strictly_positive(*b, depth)
                {
                    self.may_be_nonfinite(*a, depth)
                } else {
                    true
                }
            }
            Op::Select(cond, a, b) => {
                // A `legacy_mul` zero-guard (`select(x == 0, 0.0, mul(x, y))` or
                // `select(a == 0 || b == 0, 0.0, mul(a, b))`) already discharged `0 * Inf`
                // (e.g. `normalize(v) = v * rsqrt(dot(v, v))`); don't let that taint
                // cascade into hundreds of downstream multiplies.
                if self.float_k(*a).is_some_and(|k| k == 0.0)
                    && let V::Inst(mi) = *b
                    && matches!(self.insts[mi as usize].op, Op::Bin(Bin::Mul, ..))
                    && let V::Inst(ci) = *cond
                    && matches!(
                        self.insts[ci as usize].op,
                        Op::Cmp(pred::OEQ, ..) | Op::Bin(Bin::Or, ..)
                    )
                {
                    return false;
                }
                self.may_be_nonfinite(*a, depth) || self.may_be_nonfinite(*b, depth)
            }
            Op::Extract(src, _) => self.may_be_nonfinite(*src, depth),
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("rawBufferLoad")
                    || name.starts_with("bufferLoad")
                    || name.starts_with("textureLoad")
                    || name.starts_with("sample")
                    || name.starts_with("cbufferLoad")
                    || name.starts_with("loadInput")
                    || name == "legacyF16ToF32"
                {
                    return false;
                }
                let Some((_, code)) = args.first().and_then(|a| self.int_k(*a)) else {
                    return true;
                };
                match (code, &args[1..]) {
                    (7, [_]) => false, // Saturate
                    (6 | 12 | 13 | 22 | 26..=29, [x]) => self.may_be_nonfinite(*x, depth),
                    (23, [x]) => !self.is_strictly_positive(*x, depth) || self.may_be_nonfinite(*x, depth),
                    (24, [x]) => !self.is_nonneg_taintfree(*x, depth) || self.may_be_nonfinite(*x, depth),
                    (25, [x]) => !self.is_strictly_positive(*x, depth),
                    (35 | 36, [a, b]) => self.may_be_nonfinite(*a, depth) || self.may_be_nonfinite(*b, depth),
                    (46, [a, b, c]) => {
                        self.may_be_nonfinite(*a, depth)
                            || self.may_be_nonfinite(*b, depth)
                            || self.may_be_nonfinite(*c, depth)
                    }
                    // Exp(21) may overflow to Inf unless bounded above.
                    _ => true,
                }
            }
            _ => true,
        }
    }

    /// Loop-Invariant Code Motion (LICM): hoists loop-invariant pure arithmetic, host descriptor
    /// table loads (`SLOT_TABLES`/`SLOT_SHIFTS`/`SLOT_STRIDES`), descriptor handle creation,
    /// uniform `WaveReadLaneFirst`, and header `fixed_read` loads into each loop's dominating
    /// preheader. Processes innermost loops first so hoisted descriptor chains bubble all the
    /// way out of nested loops.
    fn hoist_loops(&mut self, passes: u32) -> bool {
        if self.blocks.len() <= 1 {
            return false;
        }
        let tree = self.dominator_tree();
        let n = self.blocks.len();
        let mut dom_depth = vec![0usize; n];
        for &b in &tree.order {
            if b != 0 && tree.idom[b] != usize::MAX {
                dom_depth[b] = dom_depth[tree.idom[b]] + 1;
            }
        }
        // Discover natural loops via back-edges `tail -> header` where `header` dominates `tail`.
        let mut loops: HashMap<usize, Vec<usize>> = HashMap::new();
        for &tail in &tree.order {
            for &header in successors(self.blocks[tail].term).iter() {
                if dominates(&tree.idom, header, tail) {
                    let entry = loops.entry(header).or_default();
                    let mut in_loop = vec![false; n];
                    for &x in entry.iter() {
                        in_loop[x] = true;
                    }
                    if !in_loop[header] {
                        in_loop[header] = true;
                        entry.push(header);
                    }
                    let mut stack = Vec::new();
                    if !in_loop[tail] {
                        in_loop[tail] = true;
                        entry.push(tail);
                        stack.push(tail);
                    }
                    while let Some(cur) = stack.pop() {
                        for &p in &tree.preds[cur] {
                            if !in_loop[p] && tree.idom[p] != usize::MAX {
                                in_loop[p] = true;
                                entry.push(p);
                                stack.push(p);
                            }
                        }
                    }
                }
            }
        }
        if loops.is_empty() {
            return false;
        }

        // Order loops innermost-first (highest dominator depth first).
        let mut headers: Vec<usize> = loops.keys().copied().collect();
        headers.sort_by(|a, b| dom_depth[*b].cmp(&dom_depth[*a]).then_with(|| a.cmp(b)));

        let effects = self.effects();
        let every_fixed = passes & FIXED != 0 && !self.stores_to_buffers();
        let module_has_discard = self.blocks.iter().flat_map(|b| &b.body).any(|&id| {
            matches!(&self.insts[id as usize].op, Op::Call(f, _) if self.funcs[*f as usize].name == "dx.op.discard")
        });
        let mut uniform_memo: Vec<Option<bool>> = vec![None; self.insts.len()];

        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[i as usize] = b;
            }
        }

        let mut rpo_pos = vec![usize::MAX; n];
        for (idx, &b) in tree.order.iter().enumerate() {
            rpo_pos[b] = idx;
        }

        let mut any_hoisted = false;
        for header in headers {
            let mut body_blocks = loops.remove(&header).unwrap();
            body_blocks.sort_by_key(|&b| rpo_pos[b]);
            let mut in_loop = vec![false; n];
            for &b in &body_blocks {
                in_loop[b] = true;
            }
            // Pick preheader: unique outside predecessor if there is one, else immediate dominator.
            let outside_preds: Vec<usize> = tree.preds[header]
                .iter()
                .copied()
                .filter(|&p| !in_loop[p] && tree.idom[p] != usize::MAX)
                .collect();
            let preheader = if outside_preds.len() == 1 {
                outside_preds[0]
            } else {
                tree.idom[header]
            };
            if preheader == usize::MAX
                || in_loop[preheader]
                || !dominates(&tree.idom, preheader, header)
            {
                continue;
            }

            let preheader_uncond = matches!(self.blocks[preheader].term, Some(Term::Br(h)) if h == header);
            loop {
                let mut round_hoisted = false;
                for &b in &body_blocks {
                    let mut seen_discard = false;
                    let body = std::mem::take(&mut self.blocks[b].body);
                    let mut kept = Vec::with_capacity(body.len());
                    for i in body {
                        // Never speculatively hoist memory/heap reads past a pixel `discard`.
                        if let Op::Call(f, _) = &self.insts[i as usize].op
                            && self.funcs[*f as usize].name == "dx.op.discard"
                        {
                            seen_discard = true;
                        }
                        let non_speculative = preheader_uncond && b == header && !seen_discard;
                        let mut inv = true;
                        for_each_operand(&self.insts[i as usize].op, |v| {
                            if let V::Inst(op) = v {
                                let db = def_block[op as usize];
                                if db == usize::MAX
                                    || in_loop[db]
                                    || !dominates(&tree.idom, db, preheader)
                                {
                                    inv = false;
                                }
                            }
                        });
                        if inv {
                            let safe = match &self.insts[i as usize].op {
                                Op::Bin(op, ..) => {
                                    // Never hoist integer div/rem (potential div-by-zero).
                                    !matches!(op, Bin::SDiv | Bin::UDiv | Bin::URem)
                                        || self.int_bits(self.insts[i as usize].ty).is_none()
                                }
                                Op::Cast(..)
                                | Op::Cmp(..)
                                | Op::Select(..)
                                | Op::Extract(..)
                                | Op::Gep(..) => true,
                                Op::Load(_) => self.class(&effects, i) == Effect::Pure,
                                Op::Call(f, _) => {
                                    let name = self.funcs[*f as usize].name.as_str();
                                    let touches_heap_or_mem = name == "dx.op.createHandleFromHeap"
                                        || name == "dx.op.annotateHandle"
                                        || name.starts_with("dx.op.cbufferLoad");
                                    if name == "dx.op.getDimensions" {
                                        false
                                    } else if touches_heap_or_mem {
                                        non_speculative
                                    } else if effects[*f as usize] == Effect::Pure {
                                        true
                                    } else if non_speculative && self.fixed_read(i, every_fixed) {
                                        true
                                    } else if preheader_uncond
                                        && !module_has_discard
                                        && self.host_table_read(i)
                                    {
                                        // Host descriptor tables (`SLOT_TABLES`/`SLOT_SHIFTS`/`SLOT_STRIDES`)
                                        // are immutable, always-bound, bounds-checked SRVs: safe to hoist
                                        // out of loop bodies into the dominating preheader.
                                        true
                                    } else if non_speculative
                                        && let Some(arg) = self.is_wave_read_first(i)
                                    {
                                        self.is_wave_uniform(arg, every_fixed, &mut uniform_memo, 16)
                                    } else {
                                        false
                                    }
                                }
                                _ => false,
                            };
                            if safe {
                                self.blocks[preheader].body.push(i);
                                def_block[i as usize] = preheader;
                                round_hoisted = true;
                                any_hoisted = true;
                                continue;
                            }
                        }
                        kept.push(i);
                    }
                    self.blocks[b].body = kept;
                }
                if !round_hoisted {
                    break;
                }
            }
        }
        any_hoisted
    }

    /// Hoists duplicate reads of the host's own immutable descriptor tables (`SLOT_TABLES`,
    /// `SLOT_SHIFTS`, `SLOT_STRIDES`) across sibling branches to their lowest common dominator
    /// so the subsequent `merge()` pass CSEs all redundant loads (and their downstream
    /// `extractvalue` / `bitcast` chains) into a single scalar-cached load.
    fn hoist_common_host_tables(&mut self) -> bool {
        if self.blocks.len() <= 1 {
            return false;
        }
        let has_discard = self.blocks.iter().flat_map(|b| &b.body).any(|&id| {
            matches!(&self.insts[id as usize].op, Op::Call(f, _) if self.funcs[*f as usize].name == "dx.op.discard")
        });
        if has_discard {
            return false;
        }
        let tree = self.dominator_tree();
        let n = self.blocks.len();
        let mut dom_depth = vec![0usize; n];
        for &b in &tree.order {
            if b != 0 && tree.idom[b] != usize::MAX {
                dom_depth[b] = dom_depth[tree.idom[b]] + 1;
            }
        }
        let lca_of = |mut a: usize, mut b: usize| -> usize {
            while a != b {
                if dom_depth[a] > dom_depth[b] {
                    a = tree.idom[a];
                } else {
                    b = tree.idom[b];
                }
            }
            a
        };

        let mut def_block = vec![usize::MAX; self.insts.len()];
        let mut groups: HashMap<Key, Vec<(usize, u32)>> = HashMap::new();
        for &b in &tree.order {
            for &p in &self.blocks[b].phis {
                def_block[p as usize] = b;
            }
            for &i in &self.blocks[b].body {
                def_block[i as usize] = b;
                if self.host_table_read(i)
                    && let Some(key) = self.key(i)
                {
                    groups.entry(key).or_default().push((b, i));
                }
            }
        }

        let mut moved: Vec<(usize, usize, u32)> = Vec::new();
        for (_, occs) in groups {
            if occs.len() < 2 {
                continue;
            }
            let mut lca = occs[0].0;
            for &(b, _) in &occs[1..] {
                lca = lca_of(lca, b);
            }
            // If one occurrence is already in `lca`, `merge()` already dominates & CSEs the rest.
            if occs.iter().any(|&(b, _)| b == lca) {
                continue;
            }
            let (src_b, rep) = occs[0];
            let mut ops_ok = true;
            for_each_operand(&self.insts[rep as usize].op, |v| {
                if let V::Inst(op) = v {
                    let db = def_block[op as usize];
                    if db == usize::MAX || !dominates(&tree.idom, db, lca) {
                        ops_ok = false;
                    }
                }
            });
            if ops_ok {
                moved.push((src_b, lca, rep));
            }
        }
        if moved.is_empty() {
            return false;
        }
        for (src_b, dst_b, inst_id) in moved {
            self.blocks[src_b].body.retain(|&id| id != inst_id);
            self.blocks[dst_b].body.push(inst_id);
        }
        true
    }

    /// Number of provably zero low bits in a 32-bit integer value (for `Or(base, k) == Add(base, k)`).
    fn known_low_zeros(&self, v: V, depth: u32) -> u32 {
        if let Some((32, k)) = self.int_k(v) {
            return (k as u32).trailing_zeros();
        }
        if depth == 0 {
            return 0;
        }
        let V::Inst(i) = v else { return 0 };
        let next = depth - 1;
        match self.insts[i as usize].op {
            Op::Bin(Bin::Shl, a, s) => match self.int_k(s) {
                Some((_, sv)) if sv < 32 => (self.known_low_zeros(a, next) + sv as u32).min(32),
                _ => 0,
            },
            Op::Bin(Bin::And, a, b) => self.known_low_zeros(a, next).max(self.known_low_zeros(b, next)),
            Op::Bin(Bin::Or | Bin::Xor | Bin::Add | Bin::Sub, a, b) => {
                self.known_low_zeros(a, next).min(self.known_low_zeros(b, next))
            }
            Op::Bin(Bin::Mul, a, b) => {
                (self.known_low_zeros(a, next) + self.known_low_zeros(b, next)).min(32)
            }
            _ => 0,
        }
    }

    /// Unwraps a clamped `rawBufferLoad` byte address into `(shift, base_terms, const_offset)`.
    /// Matches `UMin(shifted(off, shift), 0x7fff_ffc0)` or `UMin(off, 0x7fff_ffc0)`, including
    /// aligned-mask patterns `((x + 4*k) & -4) == ((x & -4) + 4*k)` and non-overlapping `Or(base, k)`.
    fn unwrap_raw_load_addr(&self, addr: V) -> Option<(Option<V>, Vec<(V, u32)>, i64)> {
        // 1. Unwrap optional outer `UMin(x, 2147483584)` (may already be elided when
        //    `known_umax(x) <= 0x7fff_ffc0`, or absent on direct/host-table byte addresses).
        let inner = if let V::Inst(umin_i) = addr
            && let Op::Call(f, args) = &self.insts[umin_i as usize].op
            && self.funcs[*f as usize].name == "dx.op.binary.i32"
            && args.len() == 3
            && self.int_k(args[0]).is_some_and(|(_, op)| op == 40)
        {
            if self.int_k(args[2]).is_some_and(|(_, k)| k == 0x7fff_ffc0) {
                args[1]
            } else if self.int_k(args[1]).is_some_and(|(_, k)| k == 0x7fff_ffc0) {
                args[2]
            } else {
                addr
            }
        } else {
            addr
        };

        // 2. Unwrap optional `shifted(off, shift)` = `Select(Cmp(IULT, Add(off, shift), shift), off, Add(off, shift))`.
        let (shift, cur) = if let V::Inst(sel_i) = inner
            && let Op::Select(cond, if_wrap, if_ok) = self.insts[sel_i as usize].op
            && let V::Inst(cmp_i) = cond
            && let Op::Cmp(pred::IULT, sum_v, shift_v) = self.insts[cmp_i as usize].op
            && sum_v == if_ok
            && let V::Inst(add_i) = sum_v
            && let Op::Bin(Bin::Add, x, y) = self.insts[add_i as usize].op
            && ((x == if_wrap && y == shift_v) || (y == if_wrap && x == shift_v))
        {
            (Some(shift_v), if_wrap)
        } else {
            (None, inner)
        };

        // 3. Collect linear `Add` terms (plus exact `And(Add(x, k), align_mask)` and
        //    disjoint `Or(aligned_base, k)`) and constant byte offset.
        //    Each term is `(value, post_mask)` where `post_mask == u32::MAX` means unmasked `value`.
        let mut terms: Vec<(V, u32)> = Vec::new();
        let mut const_off: i64 = 0;
        let mut stack = vec![cur];
        let mut steps = 0usize;
        while let Some(v) = stack.pop() {
            steps += 1;
            if steps > 16 {
                return None;
            }
            if let Some((bits, k)) = self.int_k(v) {
                if bits == 32 {
                    const_off += signed(32, k);
                    continue;
                }
                return None;
            }
            if let V::Inst(vi) = v {
                match self.insts[vi as usize].op {
                    Op::Bin(Bin::Add, x, y) => {
                        stack.push(x);
                        stack.push(y);
                        continue;
                    }
                    // `Or(x, k)` where `x` has enough low zero bits that `x & k == 0` equals `Add(x, k)`.
                    Op::Bin(Bin::Or, x, y) => {
                        if let Some((32, k)) = self.int_k(y) {
                            let ku = k as u32;
                            let lz = self.known_low_zeros(x, 6);
                            if lz >= 32 || (ku >> lz) == 0 {
                                const_off += signed(32, k);
                                stack.push(x);
                                continue;
                            }
                        } else if let Some((32, k)) = self.int_k(x) {
                            let ku = k as u32;
                            let lz = self.known_low_zeros(y, 6);
                            if lz >= 32 || (ku >> lz) == 0 {
                                const_off += signed(32, k);
                                stack.push(y);
                                continue;
                            }
                        }
                    }
                    // `And(x, m)` with low-bit alignment mask `m` (`!m + 1` is power of 2, e.g. `-4`):
                    // `((x + k) & m) == ((x & m) + k)` bit-for-bit whenever `(k & !m) == 0`.
                    Op::Bin(Bin::And, x, y) => {
                        let pair = if let Some((32, m)) = self.int_k(y) {
                            Some((x, m as u32))
                        } else if let Some((32, m)) = self.int_k(x) {
                            Some((y, m as u32))
                        } else {
                            None
                        };
                        if let Some((mut base, m)) = pair {
                            let low_bits = !m;
                            if low_bits != 0 && low_bits < 0x100 && (low_bits & (low_bits + 1)) == 0 {
                                let mut extra: i64 = 0;
                                while let V::Inst(bi) = base
                                    && let Op::Bin(Bin::Add, bx, by) = self.insts[bi as usize].op
                                {
                                    if let Some((32, k)) = self.int_k(by)
                                        && (k as u32) & low_bits == 0
                                    {
                                        extra += signed(32, k);
                                        base = bx;
                                    } else if let Some((32, k)) = self.int_k(bx)
                                        && (k as u32) & low_bits == 0
                                    {
                                        extra += signed(32, k);
                                        base = by;
                                    } else {
                                        break;
                                    }
                                }
                                const_off += extra;
                                terms.push((base, m));
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
            }
            terms.push((v, u32::MAX));
        }
        terms.sort();
        if const_off < 0 || const_off > 0x7fff_ff00 || const_off % 4 != 0 {
            return None;
        }
        Some((shift, terms, const_off))
    }

    /// Coalesces consecutive same-block scalar `rawBufferLoad.{f32,i32}` (`mask = 1`, `align >= 4`)
    /// targeting the same handle and consecutive 4-byte offsets into a single vector load
    /// (`mask = 3 / 7 / 15`), cutting VRAM load count and redundant address clamping.
    fn coalesce_loads(&mut self) -> bool {
        let effects = self.effects();
        let reached = self.reached();

        // Count uses of each instruction and verify whether a load is used solely by `Extract(_, 0)`.
        let mut non_extract0_use = vec![false; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                match &self.insts[i as usize].op {
                    Op::Extract(V::Inst(src), 0) => {
                        let _ = src;
                    }
                    op => {
                        for_each_operand(op, |v| {
                            if let V::Inst(u) = v {
                                non_extract0_use[u as usize] = true;
                            }
                        });
                    }
                }
            }
            if let Some(Term::CondBr(V::Inst(u), ..)) = blk.term {
                non_extract0_use[u as usize] = true;
            }
        }

        // Map `old_load -> (new_load, new_lane_index)` and `(load_inst, new_mask)` upgrades.
        let mut extract_remap: HashMap<u32, (u32, u32)> = HashMap::new();
        let mut mask_upgrade: Vec<(u32, i64)> = Vec::new();

        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] || blk.body.len() < 2 {
                continue;
            }
            // Process segments between `Effect::Writes`.
            let mut seg_start = 0usize;
            while seg_start < blk.body.len() {
                let mut seg_end = seg_start;
                while seg_end < blk.body.len() && self.class(&effects, blk.body[seg_end]) != Effect::Writes {
                    seg_end += 1;
                }
                if seg_end - seg_start >= 2 {
                    // Group scalar rawBufferLoads by `(func_id, handle, shift, terms, align)`.
                    type GroupKey = (u32, V, Option<V>, Vec<(V, u32)>, u64);
                    let mut groups: HashMap<GroupKey, Vec<(i64, usize, u32)>> = HashMap::new();
                    for (pos, &inst_id) in blk.body[seg_start..seg_end].iter().enumerate() {
                        if non_extract0_use[inst_id as usize] {
                            continue;
                        }
                        let Op::Call(f, args) = &self.insts[inst_id as usize].op else {
                            continue;
                        };
                        let name = self.funcs[*f as usize].name.as_str();
                        if name != "dx.op.rawBufferLoad.f32" && name != "dx.op.rawBufferLoad.i32" {
                            continue;
                        }
                        if args.len() != 6 {
                            continue;
                        }
                        let Some((_, 1)) = self.int_k(args[4]) else {
                            continue;
                        };
                        let Some((_, align)) = self.int_k(args[5]) else {
                            continue;
                        };
                        if align < 4 {
                            continue;
                        }
                        let Some((shift, terms, const_off)) = self.unwrap_raw_load_addr(args[2]) else {
                            continue;
                        };
                        groups
                            .entry((*f, args[1], shift, terms, align))
                            .or_default()
                            .push((const_off, pos, inst_id));
                    }

                    for (_, mut items) in groups {
                        if items.len() < 2 {
                            continue;
                        }
                        items.sort_by_key(|&(off, pos, _)| (off, pos));
                        // Deduplicate identical offsets (keep earliest).
                        items.dedup_by_key(|x| x.0);
                        let mut idx = 0usize;
                        while idx + 1 < items.len() {
                            let (off0, pos0, id0) = items[idx];
                            let mut run = vec![(off0, pos0, id0)];
                            let mut next = idx + 1;
                            while run.len() < 4 && next < items.len() {
                                let (off_n, pos_n, id_n) = items[next];
                                let expected_off = off0 + 4 * run.len() as i64;
                                // Require strictly increasing program order so `id0` dominates all uses of `id_n`.
                                if off_n == expected_off && pos_n > pos0 {
                                    run.push((off_n, pos_n, id_n));
                                    next += 1;
                                } else {
                                    break;
                                }
                            }
                            if run.len() >= 2 {
                                let new_mask = (1i64 << run.len()) - 1;
                                mask_upgrade.push((id0, new_mask));
                                for (lane, &(_, _, id_j)) in run.iter().enumerate().skip(1) {
                                    extract_remap.insert(id_j, (id0, lane as u32));
                                }
                                idx = next;
                            } else {
                                idx += 1;
                            }
                        }
                    }
                }
                seg_start = seg_end + 1;
            }
        }

        if mask_upgrade.is_empty() {
            return false;
        }
        let i8_ty = self.int(8);
        for (id0, new_mask) in mask_upgrade {
            let mask_v = self.int_const(i8_ty, new_mask);
            if let Op::Call(_, args) = &mut self.insts[id0 as usize].op {
                args[4] = mask_v;
            }
        }
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if let Op::Extract(V::Inst(src), 0) = self.insts[i as usize].op
                    && let Some(&(new_src, new_lane)) = extract_remap.get(&src)
                {
                    self.insts[i as usize].op = Op::Extract(V::Inst(new_src), new_lane);
                }
            }
        }
        true
    }

    /// Simplifies control flow: folds identical `CondBr(c, s, s)`, bypasses empty
    /// unconditional non-header trampolines, and merges single-predecessor linear
    /// chains (`P -> B`) while preserving loop headers and critical-edge phi trampolines.
    fn simplify_cfg(&mut self) -> bool {
        if self.blocks.len() <= 1 {
            return false;
        }
        let mut any_changed = false;
        for _ in 0..8 {
            let n = self.blocks.len();
            let tree = self.dominator_tree();
            let mut rpo = vec![usize::MAX; n];
            for (idx, &b) in tree.order.iter().enumerate() {
                rpo[b] = idx;
            }
            let mut is_loop_header = vec![false; n];
            for &b in &tree.order {
                for &p in &tree.preds[b] {
                    if rpo[p] != usize::MAX && rpo[p] >= rpo[b] {
                        is_loop_header[b] = true;
                        break;
                    }
                }
            }

            let mut round_changed = false;

            // Pass A: fold identical CondBr(c, s, s) -> Br(s) when phi values match.
            for &b in &tree.order {
                let Some(Term::CondBr(_, t, f)) = self.blocks[b].term else {
                    continue;
                };
                if t != f {
                    continue;
                }
                let s = t;
                let phis_ok = self.blocks[s].phis.iter().all(|&p| {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        return true;
                    };
                    let mut first: Option<V> = None;
                    for &(v, from) in incoming {
                        if from == b {
                            match first {
                                None => first = Some(v),
                                Some(prev) if prev != v => return false,
                                _ => {}
                            }
                        }
                    }
                    true
                });
                if !phis_ok {
                    continue;
                }
                self.blocks[b].term = Some(Term::Br(s));
                for &p in &self.blocks[s].phis {
                    if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                        let mut kept_one = false;
                        incoming.retain(|&(_, from)| {
                            if from != b {
                                true
                            } else if !kept_one {
                                kept_one = true;
                                true
                            } else {
                                false
                            }
                        });
                    }
                }
                round_changed = true;
            }

            // Pass B: bypass empty unconditional non-header trampolines `P -> B -> S`.
            for &b in &tree.order {
                if b == 0 || is_loop_header[b] {
                    continue;
                }
                let Some(Term::Br(s)) = self.blocks[b].term else {
                    continue;
                };
                if s == b || !self.blocks[b].phis.is_empty() || !self.blocks[b].body.is_empty() {
                    continue;
                }
                let preds = tree.preds[b].clone();
                let s_has_phis = !self.blocks[s].phis.is_empty();
                for p in preds {
                    if p == b || rpo[p] == usize::MAX {
                        continue;
                    }
                    let Some(p_term) = self.blocks[p].term else {
                        continue;
                    };
                    if matches!(p_term, Term::CondBr(_, t, f) if t == b && f == b) {
                        continue;
                    }
                    let already_pred = successors(Some(p_term)).contains(&s);
                    if matches!(p_term, Term::CondBr(_, t, f) if t != s && f != s)
                        && (tree.preds[s].len() >= 2 || is_loop_header[s])
                    {
                        continue;
                    }
                    if s_has_phis && already_pred {
                        let compatible = self.blocks[s].phis.iter().all(|&phi| {
                            let Op::Phi(incoming) = &self.insts[phi as usize].op else {
                                return true;
                            };
                            let vb = incoming.iter().find(|&&(_, from)| from == b).map(|&(v, _)| v);
                            let vp = incoming.iter().find(|&&(_, from)| from == p).map(|&(v, _)| v);
                            vb.is_some() && vb == vp
                        });
                        if !compatible {
                            continue;
                        }
                    }
                    let new_term = match p_term {
                        Term::Br(x) if x == b => Term::Br(s),
                        Term::CondBr(c, t, f) if t == b => {
                            if f == s { Term::Br(s) } else { Term::CondBr(c, s, f) }
                        }
                        Term::CondBr(c, t, f) if f == b => {
                            if t == s { Term::Br(s) } else { Term::CondBr(c, t, s) }
                        }
                        _ => continue,
                    };
                    self.blocks[p].term = Some(new_term);
                    if s_has_phis && !already_pred {
                        for &phi in &self.blocks[s].phis {
                            if let Op::Phi(incoming) = &mut self.insts[phi as usize].op
                                && let Some(&(v, _)) = incoming.iter().find(|&&(_, from)| from == b)
                            {
                                incoming.push((v, p));
                            }
                        }
                    }
                    round_changed = true;
                }
            }

            if round_changed {
                let reached = self.reached();
                let (blocks, insts) = (&mut self.blocks, &mut self.insts);
                for (b, blk) in blocks.iter_mut().enumerate() {
                    if reached[b] {
                        for &p in &blk.phis {
                            if let Op::Phi(incoming) = &mut insts[p as usize].op {
                                incoming.retain(|&(_, from)| reached[from]);
                            }
                        }
                    } else {
                        blk.body.clear();
                        blk.phis.clear();
                        blk.term = None;
                    }
                }
                any_changed = true;
                continue;
            }

            // Pass C: merge linear single-predecessor chain `P -> B` (`P.term == Br(B)`).
            let mut touched = vec![false; n];
            for &b in &tree.order {
                if b == 0 || is_loop_header[b] || touched[b] || !self.blocks[b].phis.is_empty() {
                    continue;
                }
                if tree.preds[b].len() != 1 {
                    continue;
                }
                let p = tree.preds[b][0];
                if p == b
                    || touched[p]
                    || !matches!(self.blocks[p].term, Some(Term::Br(t)) if t == b)
                {
                    continue;
                }
                let Some(b_term) = self.blocks[b].term else {
                    continue;
                };
                let mut b_body = std::mem::take(&mut self.blocks[b].body);
                self.blocks[p].body.append(&mut b_body);
                self.blocks[p].term = Some(b_term);
                self.blocks[b].term = None;
                let succs = successors(Some(b_term));
                for (idx, &s) in succs.iter().enumerate() {
                    if succs[..idx].contains(&s) {
                        continue;
                    }
                    for &phi in &self.blocks[s].phis {
                        if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                            for (_, from) in incoming.iter_mut() {
                                if *from == b {
                                    *from = p;
                                }
                            }
                        }
                    }
                }
                touched[p] = true;
                touched[b] = true;
                round_changed = true;
            }
            if !round_changed {
                break;
            }
            any_changed = true;
        }
        any_changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        let low16 = |ty: Ty| matches!(self.types[ty.0 as usize], TypeDef::Half | TypeDef::Int(16));
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                u.low_precision |= low16(inst.ty);
                for_each_operand(&inst.op, |v| {
                    let t = self.type_of(v);
                    u.int64 |= wide(t);
                    u.low_precision |= low16(t);
                });
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name.starts_with("atomic") && name.ends_with(".i64") {
                    u.atomic64 = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink_func(m: &mut Module, name: &str, arg_ty: Ty) -> V {
        let void = m.void();
        let fty = m.func_ty(void, vec![arg_ty]);
        m.function(name, fty, None, false)
    }

    fn src_i32_func(m: &mut Module) -> V {
        let i32_ty = m.int(32);
        let fty = m.func_ty(i32_ty, vec![]);
        m.function("dx.op.waveGetLaneIndex", fty, Some(Attr::ReadNone), false)
    }

    #[test]
    fn known_umax_eliminates_redundant_umin_and_mask_and_cmp() {
        let mut m = Module::default();
        let i32_ty = m.int(32);
        let i1_ty = m.int(1);
        let b0 = m.new_block();

        let lane_fn = src_i32_func(&mut m);
        let lane = m.call(b0, lane_fn, vec![]); // known_umax == 63

        let bin_fn = {
            let fty = m.func_ty(i32_ty, vec![i32_ty, i32_ty, i32_ty]);
            m.function("dx.op.binary.i32", fty, Some(Attr::ReadNone), false)
        };
        let umin_op = m.i32(40);
        let lim = m.i32(0x7fff_ffc0);
        let clamped = m.call(b0, bin_fn, vec![umin_op, lane, lim]);

        let mask7 = m.i32(0x7f);
        let masked = m.bin(b0, Bin::And, clamped, mask7);

        let k64 = m.i32(64);
        let lt = m.cmp(b0, pred::IULT, masked, k64); // 63 < 64 => always true

        let sink_i = sink_func(&mut m, "dx.op.sink.i32", i32_ty);
        let sink_b = sink_func(&mut m, "dx.op.sink.i1", i1_ty);
        m.call(b0, sink_i, vec![masked]);
        m.call(b0, sink_b, vec![lt]);
        m.blocks[b0].term = Some(Term::Ret);

        m.optimise(ALL);

        // Both the UMin clamp and `& 0x7f` must disappear; `lt` must fold to `true`.
        let body = &m.blocks[b0].body;
        assert_eq!(body.len(), 3, "expected only lane + 2 sinks, got {body:?}");
        let Op::Call(_, ref args_i) = m.insts[body[1] as usize].op else {
            panic!("expected sink_i");
        };
        assert_eq!(args_i[0], lane);
        let Op::Call(_, ref args_b) = m.insts[body[2] as usize].op else {
            panic!("expected sink_b");
        };
        assert_eq!(m.int_k(args_b[0]), Some((1, 1)));
    }

    #[test]
    fn folds_self_sub_xor_select_not_bool_roundtrip_and_bfe() {
        let mut m = Module::default();
        let i32_ty = m.int(32);
        let i1_ty = m.int(1);
        let f16_ty = m.half();
        let f32_ty = m.float();
        let b0 = m.new_block();

        let lane_fn = src_i32_func(&mut m);
        let x = m.call(b0, lane_fn, vec![]);
        let zero_sub = m.bin(b0, Bin::Sub, x, x);
        let zero_xor = m.bin(b0, Bin::Xor, x, x);
        let sum_zero = m.bin(b0, Bin::Add, zero_sub, zero_xor);

        let k5 = m.i32(5);
        let cond = m.cmp(b0, pred::EQ, x, k5);
        let t = m.bool(true);
        let not_c = m.bin(b0, Bin::Xor, cond, t);
        let k1 = m.i32(1);
        let k0 = m.i32(0);
        // Select(!cond, 0, 1) == Select(cond, 1, 0), then `!= 0` folds directly to `cond`.
        let sel = m.select(b0, not_c, k0, k1);
        let rt = m.cmp(b0, pred::NE, sel, k0);

        // Constant Ubfe(width=8, off=4, val=0xABCD) == 0xBC.
        let tert_fn = {
            let fty = m.func_ty(i32_ty, vec![i32_ty, i32_ty, i32_ty, i32_ty]);
            m.function("dx.op.tertiary.i32", fty, Some(Attr::ReadNone), false)
        };
        let (op52, kw, koff, kval) = (m.i32(52), m.i32(8), m.i32(4), m.i32(0xABCD));
        let ubfe = m.call(b0, tert_fn, vec![op52, kw, koff, kval]);

        // WaveReadLaneFirst(const) -> const.
        let wrlf_fn = {
            let fty = m.func_ty(i32_ty, vec![i32_ty, i32_ty]);
            m.function("dx.op.waveReadLaneFirst.i32", fty, Some(Attr::ReadOnly), false)
        };
        let (op118, k42) = (m.i32(118), m.i32(42));
        let wrlf = m.call(b0, wrlf_fn, vec![op118, k42]);

        // FpTrunc(FpExt(half)) -> half.
        let i16_ty = m.int(16);
        let h_bits = m.int_const(i16_ty, 0x3C00);
        let h_in = m.cast(b0, Cast::Bitcast, h_bits, f16_ty);
        let ext = m.cast(b0, Cast::FpExt, h_in, f32_ty);
        let trunc = m.cast(b0, Cast::FpTrunc, ext, f16_ty);

        let sink_i = sink_func(&mut m, "dx.op.sink.i32", i32_ty);
        let sink_b = sink_func(&mut m, "dx.op.sink.i1", i1_ty);
        let sink_h = sink_func(&mut m, "dx.op.sink.f16", f16_ty);
        m.call(b0, sink_i, vec![sum_zero]);
        m.call(b0, sink_b, vec![rt]);
        m.call(b0, sink_i, vec![ubfe]);
        m.call(b0, sink_i, vec![wrlf]);
        m.call(b0, sink_h, vec![trunc]);
        m.blocks[b0].term = Some(Term::Ret);

        m.optimise(ALL);

        let body = &m.blocks[b0].body;
        let sink_args: Vec<V> = body
            .iter()
            .filter_map(|&id| match &m.insts[id as usize].op {
                Op::Call(f, args) if m.funcs[*f as usize].name.starts_with("dx.op.sink.") => {
                    Some(args[0])
                }
                _ => None,
            })
            .collect();
        assert_eq!(sink_args.len(), 5);
        assert_eq!(m.int_k(sink_args[0]), Some((32, 0)));
        assert_eq!(sink_args[1], cond);
        assert_eq!(m.int_k(sink_args[2]), Some((32, 0xBC)));
        assert_eq!(m.int_k(sink_args[3]), Some((32, 42)));
        assert!(matches!(sink_args[4], V::Const(_)));
    }

    #[test]
    fn hoist_loops_does_not_speculate_heap_read_past_discard() {
        let mut m = Module::default();
        let i32_ty = m.int(32);
        let i1_ty = m.int(1);
        let void = m.void();
        let pre = m.new_block();
        let hdr = m.new_block();
        let exit = m.new_block();

        let lane_fn = src_i32_func(&mut m);
        let cond_v = m.call(pre, lane_fn, vec![]);
        let k0 = m.i32(0);
        let cond = m.cmp(pre, pred::EQ, cond_v, k0);
        m.blocks[pre].term = Some(Term::Br(hdr));

        let discard_fn = {
            let fty = m.func_ty(void, vec![i32_ty, i1_ty]);
            m.function("dx.op.discard", fty, None, false)
        };
        let heap_fn = {
            let fty = m.func_ty(i32_ty, vec![i32_ty, i32_ty, i1_ty, i1_ty]);
            m.function("dx.op.createHandleFromHeap", fty, Some(Attr::ReadNone), false)
        };
        let sink_i = sink_func(&mut m, "dx.op.sink.i32", i32_ty);

        let op82 = m.i32(82);
        m.call(hdr, discard_fn, vec![op82, cond]);
        let op218 = m.i32(218);
        let f_bool = m.bool(false);
        let h = m.call(hdr, heap_fn, vec![op218, cond_v, f_bool, f_bool]);
        m.call(hdr, sink_i, vec![h]);
        m.blocks[hdr].term = Some(Term::CondBr(cond, hdr, exit));
        m.blocks[exit].term = Some(Term::Ret);

        m.optimise(ALL);

        // `createHandleFromHeap` comes after `dx.op.discard` in the loop header and must NOT be hoisted into `pre`.
        let hoisted = m.blocks[pre].body.iter().any(|&id| {
            matches!(&m.insts[id as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.createHandleFromHeap")
        });
        assert!(!hoisted, "createHandleFromHeap must not be hoisted past dx.op.discard");
    }

    #[test]
    fn wave3_sign_bit_i64_narrow_bounded_nonzero_and_load_coalesce() {
        let mut m = Module::default();
        let i32_ty = m.int(32);
        let i64_ty = m.int(64);
        let i1_ty = m.int(1);
        let i8_ty = m.int(8);
        let f32_ty = m.float();
        let i8_ptr = m.ptr(i8_ty);
        let handle_ty = m.named_struct("dx.types.Handle", vec![i8_ptr]);
        let res_ret_ty = m.named_struct(
            "dx.types.ResRet.f32",
            vec![f32_ty, f32_ty, f32_ty, f32_ty, i32_ty],
        );
        let b0 = m.new_block();

        let lane_fn = src_i32_func(&mut m);
        let x = m.call(b0, lane_fn, vec![]);

        // 1. `icmp ne (lshr x, 31), 0` -> `icmp slt x, 0`
        let k31 = m.i32(31);
        let k0 = m.i32(0);
        let sh31 = m.bin(b0, Bin::LShr, x, k31);
        let sign_bit = m.cmp(b0, pred::NE, sh31, k0);

        // 2. `trunc i64 (shl (or (zext x), (shl (zext x), 32)), 2)` -> `shl i32 x, 2`,
        //    then `(y + 34720) - 34720` -> `y`, then `lshr(y, 2)` -> `and(x, 0x3fffffff)`.
        let k32_64 = m.int_const(i64_ty, 32);
        let k2_64 = m.int_const(i64_ty, 2);
        let k34720 = m.i32(34720);
        let k2 = m.i32(2);
        let lo64 = m.cast(b0, Cast::ZExt, x, i64_ty);
        let hi64 = m.bin(b0, Bin::Shl, lo64, k32_64);
        let or64 = m.bin(b0, Bin::Or, lo64, hi64);
        let shl64 = m.bin(b0, Bin::Shl, or64, k2_64);
        let tr32 = m.cast(b0, Cast::Trunc, shl64, i32_ty);
        let added = m.bin(b0, Bin::Add, tr32, k34720);
        let subbed = m.bin(b0, Bin::Sub, added, k34720);
        let shrunk = m.bin(b0, Bin::LShr, subbed, k2);

        // 3. `bounded_nonzero` on `bitcast(select(c, +1.0, -1.0))` folds `fcmp oeq ..., 0.0 -> false`,
        //    and `bounded_in` proves `1.0 / FMax(1e-6, f)` and `Rsqrt(FMax(1e-6, f))` are finite!
        let pos1_i = m.i32(1.0f32.to_bits());
        let neg1_i = m.i32((-1.0f32).to_bits());
        let pm1_i = m.select(b0, sign_bit, pos1_i, neg1_i);
        let pm1 = m.cast(b0, Cast::Bitcast, pm1_i, f32_ty);
        assert!(m.bounded_nonzero(pm1, 8));
        let fzero = m.f32(0);
        let is_zero = m.cmp(b0, pred::OEQ, pm1, fzero);

        let fbin_fn = {
            let fty = m.func_ty(f32_ty, vec![i32_ty, f32_ty, f32_ty]);
            m.function("dx.op.binary.f32", fty, Some(Attr::ReadNone), false)
        };
        let fun_fn = {
            let fty = m.func_ty(f32_ty, vec![i32_ty, f32_ty]);
            m.function("dx.op.unary.f32", fty, Some(Attr::ReadNone), false)
        };
        let xf = m.cast(b0, Cast::Bitcast, x, f32_ty);
        let op35 = m.i32(35);
        let eps = m.f32(1e-6f32.to_bits());
        let fone = m.f32(1.0f32.to_bits());
        let op25 = m.i32(25);
        let guarded = m.call(b0, fbin_fn, vec![op35, eps, xf]);
        let rcp = m.bin(b0, Bin::SDiv, fone, guarded);
        let rsq = m.call(b0, fun_fn, vec![op25, guarded]);
        assert!(m.bounded(rcp, 8).is_some(), "1/FMax(1e-6, x) must be provably bounded");
        assert!(m.bounded(rsq, 8).is_some(), "Rsqrt(FMax(1e-6, x)) must be provably bounded");

        // 4. `coalesce_loads` on non-zero struct offset (`+144`) AND `((x + 4*k) & -4)`!
        let umin_fn = {
            let fty = m.func_ty(i32_ty, vec![i32_ty, i32_ty, i32_ty]);
            m.function("dx.op.binary.i32", fty, Some(Attr::ReadNone), false)
        };
        let raw_fn = {
            let fty = m.func_ty(res_ret_ty, vec![i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty]);
            m.function("dx.op.rawBufferLoad.f32", fty, Some(Attr::ReadOnly), false)
        };
        let h = m.undef(handle_ty);
        let k144 = m.i32(144);
        let km4 = m.i32((-4i32) as u32);
        let op40 = m.i32(40);
        let klim = m.i32(0x7fff_ffc0);
        let op139 = m.i32(139);
        let undef_i = m.undef(i32_ty);
        let mask1 = m.i8(1);
        let align4 = m.i32(4);
        let base = m.bin(b0, Bin::Add, x, k144);
        let mut loaded = Vec::new();
        for off in [0u32, 4, 8, 12] {
            let p = if off == 0 {
                base
            } else {
                let ko = m.i32(off);
                m.bin(b0, Bin::Add, base, ko)
            };
            let m4 = m.bin(b0, Bin::And, p, km4);
            let c = m.call(b0, umin_fn, vec![op40, m4, klim]);
            let ld = m.call(b0, raw_fn, vec![op139, h, c, undef_i, mask1, align4]);
            loaded.push(m.extract(b0, ld, 0));
        }

        let sink_b = sink_func(&mut m, "dx.op.sink.i1", i1_ty);
        let sink_i = sink_func(&mut m, "dx.op.sink.i32", i32_ty);
        let sink_f = sink_func(&mut m, "dx.op.sink.f32", f32_ty);
        m.call(b0, sink_b, vec![sign_bit]);
        m.call(b0, sink_b, vec![is_zero]);
        m.call(b0, sink_i, vec![shrunk]);
        for v in loaded {
            m.call(b0, sink_f, vec![v]);
        }
        m.blocks[b0].term = Some(Term::Ret);

        m.optimise(ALL);

        // Zero i64 instructions should survive!
        let any_i64 = m.blocks[b0].body.iter().any(|&id| m.int_bits(m.insts[id as usize].ty) == Some(64));
        assert!(!any_i64, "dead i64 shift chain should narrow completely to i32");

        // All 4 scalar rawBufferLoads should coalesce into ONE mask=15 load!
        let raw_loads: Vec<u32> = m.blocks[b0]
            .body
            .iter()
            .copied()
            .filter(|&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.rawBufferLoad.f32"))
            .collect();
        assert_eq!(raw_loads.len(), 1, "expected 4 scalar loads to coalesce into 1 vector load");
        let Op::Call(_, ref rargs) = m.insts[raw_loads[0] as usize].op else { unreachable!() };
        assert_eq!(m.int_k(rargs[4]), Some((8, 15)));

        // `is_zero` (`fcmp oeq ±1.0, 0.0`) must fold to `false`!
        let sink_b_args: Vec<V> = m.blocks[b0]
            .body
            .iter()
            .filter_map(|&id| match &m.insts[id as usize].op {
                Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.sink.i1" => Some(args[0]),
                _ => None,
            })
            .collect();
        assert_eq!(m.int_k(sink_b_args[1]), Some((1, 0)));
    }
}
