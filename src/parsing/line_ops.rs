//! The ops of one line, most of them packed.

use std::collections::HashMap;

use super::{ClearAmount, Scope, ScopeStackOp};

/// Ops in the bytes they take: a step from the place before, and which op it is.
///
/// A line of a megabyte comes to a million ops, and a `(usize, ScopeStackOp)`
/// is thirty-two bytes where most of them are three of these.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Packed {
    bytes: Vec<u8>,
    /// Every scope pushed, once, and where each is in the list.
    scopes: Vec<Scope>,
    places: HashMap<Scope, usize>,
    /// The offset of the last op, which the next one's is a step from.
    last: usize,
    len: usize,
    /// How many bytes there were and what `last` was before every
    /// [`MARK_EVERY`]th op: where to go on from to take the ones after it out.
    marks: Vec<(usize, usize)>,
}

const MARK_EVERY: usize = 4096;

/// What an op is, in the low bits of its number: the rest of it is the scope
/// pushed, how many are popped or cleared, or which of the others it is.
const PUSH: u64 = 0;
const POP: u64 = 1;
const CLEAR: u64 = 2;
const OTHER: u64 = 3;

impl Packed {
    fn push(&mut self, at: usize, op: &ScopeStackOp) {
        if self.len.is_multiple_of(MARK_EVERY) {
            self.marks.push((self.bytes.len(), self.last));
        }
        // A step back is rare and small; one bit says which way it is.
        let step = at.wrapping_sub(self.last) as i64;
        self.number(((step << 1) ^ (step >> 63)) as u64);
        let (kind, value) = match op {
            ScopeStackOp::Push(scope) => {
                let next = self.scopes.len();
                let place = *self.places.entry(*scope).or_insert(next);
                if place == next {
                    self.scopes.push(*scope);
                }
                (PUSH, place)
            }
            ScopeStackOp::Pop(count) => (POP, *count),
            ScopeStackOp::Clear(ClearAmount::TopN(count)) => (CLEAR, *count),
            ScopeStackOp::Clear(ClearAmount::All) => (OTHER, 0),
            ScopeStackOp::Restore => (OTHER, 1),
            ScopeStackOp::Noop => (OTHER, 2),
        };
        self.number((value as u64) << 2 | kind);
        self.last = at;
        self.len += 1;
    }

    /// Seven bits a byte, the high one saying that there are more.
    fn number(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.bytes.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.bytes.push(value as u8);
    }

    /// Keep the first `len`. The scopes only the others pushed stay listed.
    fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        let mark = len / MARK_EVERY;
        let (bytes, last) = self.marks[mark];
        let mut kept = PackedIter {
            bytes: &self.bytes[bytes..],
            scopes: &self.scopes,
            last,
            left: self.len - mark * MARK_EVERY,
        };
        for _ in 0..len % MARK_EVERY {
            kept.next();
        }
        self.last = kept.last;
        let left = kept.bytes.len();
        self.bytes.truncate(self.bytes.len() - left);
        self.marks.truncate(len.div_ceil(MARK_EVERY));
        self.len = len;
    }

    fn iter(&self) -> PackedIter<'_> {
        PackedIter {
            bytes: &self.bytes,
            scopes: &self.scopes,
            last: 0,
            left: self.len,
        }
    }
}

#[derive(Clone, Debug)]
struct PackedIter<'a> {
    bytes: &'a [u8],
    scopes: &'a [Scope],
    last: usize,
    left: usize,
}

impl PackedIter<'_> {
    fn number(&mut self) -> Option<u64> {
        let mut value = 0;
        let mut shift = 0;
        loop {
            let (&byte, rest) = self.bytes.split_first()?;
            self.bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
            shift += 7;
        }
    }
}

impl Iterator for PackedIter<'_> {
    type Item = (usize, ScopeStackOp);

    fn next(&mut self) -> Option<Self::Item> {
        let step = self.number()?;
        let step = (step >> 1) as i64 ^ -((step & 1) as i64);
        self.last = self.last.wrapping_add(step as usize);
        let op = self.number()?;
        let value = (op >> 2) as usize;
        self.left -= 1;
        let op = match (op & 3, value) {
            (PUSH, place) => ScopeStackOp::Push(*self.scopes.get(place)?),
            (POP, count) => ScopeStackOp::Pop(count),
            (CLEAR, count) => ScopeStackOp::Clear(ClearAmount::TopN(count)),
            (_, 0) => ScopeStackOp::Clear(ClearAmount::All),
            (_, 1) => ScopeStackOp::Restore,
            _ => ScopeStackOp::Noop,
        };
        Some((self.last, op))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

/// The ops of a line, as [`ParseState::parse_line_packed`] answers with them:
/// in order, and of a long line in about a tenth of the memory a list of them
/// takes.
///
/// [`ParseState::parse_line_packed`]: struct.ParseState.html#method.parse_line_packed
#[derive(Clone, Debug, Default)]
pub struct LineOps {
    /// None for nearly every line, which is then as cheap to keep as a list.
    packed: Option<Box<Packed>>,
    /// The ones after those.
    rest: Vec<(usize, ScopeStackOp)>,
}

impl LineOps {
    /// Each op and the byte of the line it is at, as `ParseLineOutput::ops` has them.
    pub fn iter(&self) -> impl Iterator<Item = (usize, ScopeStackOp)> + Clone + '_ {
        let packed = self.packed.as_deref().map(Packed::iter);
        packed
            .into_iter()
            .flatten()
            .chain(self.rest.iter().cloned())
    }

    /// How many ops there are.
    pub fn len(&self) -> usize {
        self.packed.as_ref().map_or(0, |packed| packed.len) + self.rest.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The same ops as a list.
    pub fn into_vec(self) -> Vec<(usize, ScopeStackOp)> {
        let len = self.len();
        let Some(packed) = self.packed else {
            return self.rest;
        };
        let mut all = Vec::with_capacity(len);
        all.extend(packed.iter());
        all.extend(self.rest);
        all
    }

    /// Take `ops` in, packed. Only into one with nothing in `rest`, which is
    /// what a line still being parsed has.
    pub(super) fn pack(&mut self, ops: &mut Vec<(usize, ScopeStackOp)>) {
        debug_assert!(self.rest.is_empty());
        let packed = self.packed.get_or_insert_default();
        for (at, op) in ops.drain(..) {
            packed.push(at, &op);
        }
    }

    /// Keep the first `len` of a line still being parsed.
    pub(super) fn truncate(&mut self, len: usize) {
        debug_assert!(self.rest.is_empty());
        if let Some(packed) = &mut self.packed {
            packed.truncate(len);
        }
    }

    /// These, and `rest` after them.
    pub(super) fn followed_by(mut self, rest: Vec<(usize, ScopeStackOp)>) -> LineOps {
        debug_assert!(self.rest.is_empty());
        self.rest = rest;
        // Grown by doubling, for a line that was still going.
        if let Some(packed) = &mut self.packed {
            packed.bytes.shrink_to_fit();
        }
        self
    }
}

impl From<Vec<(usize, ScopeStackOp)>> for LineOps {
    fn from(rest: Vec<(usize, ScopeStackOp)>) -> LineOps {
        LineOps { packed: None, rest }
    }
}

/// The same ops, wherever each is kept.
impl PartialEq for LineOps {
    fn eq(&self, other: &LineOps) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for LineOps {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_ops_come_back_as_they_went_in() {
        let scope = |name: &str| Scope::new(name).unwrap();
        let ops = vec![
            (0, ScopeStackOp::Push(scope("source.a"))),
            (0, ScopeStackOp::Clear(ClearAmount::TopN(3))),
            (0, ScopeStackOp::Clear(ClearAmount::All)),
            (7, ScopeStackOp::Push(scope("string.a"))),
            (300, ScopeStackOp::Push(scope("source.a"))),
            // A capture can come out before the op it follows.
            (12, ScopeStackOp::Pop(200)),
            (1 << 40, ScopeStackOp::Restore),
            (1 << 40, ScopeStackOp::Noop),
            (0, ScopeStackOp::Pop(1)),
        ];
        for count in 0..=ops.len() {
            let mut first = ops[..count / 2].to_vec();
            let mut second = ops[count / 2..count].to_vec();
            let mut all = LineOps::default();
            all.pack(&mut first);
            all.pack(&mut second);
            let all = all.followed_by(ops[count..].to_vec());
            assert_eq!(all.len(), ops.len());
            assert_eq!(all, LineOps::from(ops.clone()));
            assert_eq!(all.into_vec(), ops);
        }
        assert!(LineOps::default().is_empty());
    }

    #[test]
    fn packed_ops_cut_short_go_on_from_there() {
        let scopes: Vec<_> = (0..40)
            .map(|n| Scope::new(&format!("a.b{n}")).unwrap())
            .collect();
        let op = |n: usize| match n % 3 {
            0 => (n * 5, ScopeStackOp::Pop(n % 7)),
            _ => (n * 5, ScopeStackOp::Push(scopes[n % 40])),
        };
        let mut wanted: Vec<_> = (0..3 * MARK_EVERY + 100).map(op).collect();
        let mut all = LineOps::default();
        all.pack(&mut wanted.clone());
        for len in [
            wanted.len(),
            3 * MARK_EVERY + 1,
            3 * MARK_EVERY,
            3 * MARK_EVERY - 1,
            MARK_EVERY + 7,
            MARK_EVERY,
            1,
            0,
        ] {
            all.truncate(len);
            wanted.truncate(len);
            assert_eq!(all.clone().into_vec(), wanted, "{len}");
            // What is packed next follows what was kept.
            let mut more: Vec<_> = (len + 9..len + 9 + MARK_EVERY).map(op).collect();
            wanted.extend(more.iter().cloned());
            all.pack(&mut more);
            assert_eq!(all.clone().into_vec(), wanted, "{len}");
        }
    }
}
