// see DESIGN.md
use std::cmp::{min, Ordering};
use std::collections::HashMap;
use std::fmt;
use std::mem;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::de::{Deserialize, Deserializer, Error, Visitor};
use serde::ser::{Serialize, Serializer};
use serde_derive::{Deserialize, Serialize};
use std::sync::LazyLock;

/// Scope related errors
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ScopeError {
    #[error("Tried to restore cleared scopes, but none were cleared")]
    NoClearedScopesToRestore,
}

/// Multiplier on the power of 2 for MatchPower. This is only useful if you compute your own
/// [`MatchPower`] scores
///
/// [`MatchPower`]: struct.MatchPower.html
pub const ATOM_LEN_BITS: u16 = 3;

/// The repository every [`Scope`] is interned in. Reached through
/// [`with_scope_repo`], which does not tie callers to how it is shared (#626).
static SCOPE_REPO: LazyLock<Mutex<ScopeRepository>> =
    LazyLock::new(|| Mutex::new(ScopeRepository::new()));

pub(crate) fn lock_global_scope_repo() -> MutexGuard<'static, ScopeRepository> {
    // An atom is a push and an insert, so what a panic elsewhere left is whole.
    SCOPE_REPO.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` with the repository every [`Scope`] is interned in, held for the
/// whole call: building or reading back many scopes takes it once rather than
/// once each, which is what `SCOPE_REPO` was public for (#575, #626).
///
/// `f` has to go through the repository it is given: anything else that builds
/// or prints a scope, [`Scope::new`] and its `Debug` included, takes the same
/// lock and would wait for `f` forever.
///
/// ```
/// use syntect::parsing::with_scope_repo;
///
/// let names = with_scope_repo(|repo| {
///     let scope = repo.build("source.rust meta.block").unwrap();
///     repo.to_string(scope)
/// });
/// assert_eq!(names, "source.rust meta.block");
/// ```
pub fn with_scope_repo<R>(f: impl FnOnce(&mut ScopeRepository) -> R) -> R {
    f(&mut lock_global_scope_repo())
}

/// A hierarchy of atoms with semi-standardized names used to accord semantic information to a
/// specific piece of text.
///
/// These are generally written with the atoms separated by dots, and - by convention - atoms are
/// all lowercase alphanumeric.
///
/// Example scopes: `text.plain`, `punctuation.definition.string.begin.ruby`,
/// `meta.function.parameters.rust`
///
/// `syntect` uses an optimized format for storing these that allows super fast comparison and
/// determining if one scope is a prefix of another. It also always takes 16 bytes of space. It
/// accomplishes this by using a global repository to store string values and using bit-packed 16
/// bit numbers to represent and compare atoms. Like "atoms" or "symbols" in other languages. This
/// means that while comparing and prefix are fast, extracting a string is relatively slower but
/// ideally should be very rare.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Copy, Default, Hash)]
pub struct Scope {
    a: u64,
    b: u64,
}

/// Not all strings are valid scopes
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseScopeError {
    /// Due to a limitation of the current optimized internal representation
    /// scopes can be at most 8 atoms long. No longer given: a longer one is
    /// cut to its first 8.
    #[error("Too long scope. Scopes can be at most 8 atoms long.")]
    TooLong,
    /// The internal representation uses 16 bits per atom, so if all scopes ever
    /// used by the program have more than 2^16-2 atoms, things break
    #[error("Too many atoms. Max 2^16-2 atoms allowed.")]
    TooManyAtoms,
}

/// The structure used to keep track of the mapping between scope atom numbers and their string
/// names
///
/// It is only exposed so that [`with_scope_repo`] can build or read a bunch of scopes at once
/// without thrashing the lock. In general, you should just use [`Scope::new()`].
///
/// Only [`Scope`]s created by the same repository have valid comparison results.
///
/// [`Scope::new()`]: struct.Scope.html#method.new
/// [`Scope`]: struct.Scope.html
#[derive(Debug)]
pub struct ScopeRepository {
    atoms: Vec<String>,
    atom_index_map: HashMap<String, usize>,
}

/// A stack/sequence of scopes for representing hierarchies for a given token of text
///
/// This is also used within [`ScopeSelectors`].
///
/// In Sublime Text, the scope stack at a given point can be seen by pressing `ctrl+shift+p`. Also
/// see [the TextMate docs](https://manual.macromates.com/en/scope_selectors).
///
/// Example for a JS string inside a script tag in a Rails `ERB` file:
/// `text.html.ruby text.html.basic source.js.embedded.html string.quoted.double.js`
///
/// [`ScopeSelectors`]: ../highlighting/struct.ScopeSelectors.html
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScopeStack {
    clear_stack: Vec<Vec<Scope>>,
    pub scopes: Vec<Scope>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum ClearAmount {
    TopN(usize),
    All,
}

/// A change to a scope stack
///
/// Generally, `Noop` is only used internally and you won't need to worry about getting one back
/// from calling a public function.
///
/// The change from a `ScopeStackOp` can be applied via [`ScopeStack::apply`].
///
/// [`ScopeStack::apply`]: struct.ScopeStack.html#method.apply
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeStackOp {
    Push(Scope),
    Pop(usize),
    /// Used for the `clear_scopes` feature
    Clear(ClearAmount),
    /// Restores cleared scopes
    Restore,
    Noop,
}

/// Used for [`ScopeStack::apply_with_hook`]
///
/// [`ScopeStack::apply_with_hook`]: struct.ScopeStack.html#method.apply_with_hook
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BasicScopeStackOp {
    Push(Scope),
    Pop,
}

fn pack_as_u16s(atoms: &[usize]) -> Result<Scope, ParseScopeError> {
    let mut res = Scope { a: 0, b: 0 };

    for (i, &n) in atoms.iter().enumerate() {
        if n >= (u16::MAX as usize) - 2 {
            return Err(ParseScopeError::TooManyAtoms);
        }
        let small = (n + 1) as u64; // +1 since we reserve 0 for unused

        if i < 4 {
            let shift = (3 - i) * 16;
            res.a |= small << shift;
        } else {
            let shift = (7 - i) * 16;
            res.b |= small << shift;
        }
    }
    Ok(res)
}

impl ScopeRepository {
    fn new() -> ScopeRepository {
        ScopeRepository {
            atoms: Vec::new(),
            atom_index_map: HashMap::new(),
        }
    }

    /// # Errors
    ///
    /// `ParseScopeError::TooManyAtoms` once the repository holds 2^16-2 distinct atoms. A scope of more than 8 atoms keeps its first 8.
    pub fn build(&mut self, s: &str) -> Result<Scope, ParseScopeError> {
        if s.is_empty() {
            return Ok(Scope { a: 0, b: 0 });
        }
        // An empty component is not an atom, wherever it is.
        // This used to drop the trailing ones (`trim_end_matches('.')`) and intern
        // the rest, so `meta.annotation..identifier.java` came out three atoms
        // deep with an atom named "" in the middle and could never match
        // `meta.annotation.identifier.java`.
        //
        // ST ignores them all — asked directly, with a token scoped
        // `keyword.foo.bar` and one assertion per shape
        // (four `double_dot_*` probes): `keyword..foo.bar`,
        // `.keyword.foo.bar` and `keyword.foo.bar..` all pass, and
        // `keyword..zzz.bar` fails with "scope does not match", so the selector
        // is being evaluated rather than waved through.
        //
        // `syntax_test_java.java:10197` is the file: nine assertions asking for
        // `meta.annotation..identifier.java`, which ST passes and this failed.
        // The internal representation supports at most 8 atoms (packed into
        // two u64 fields). Scopes with more atoms are silently truncated to
        // 8; the first 8 atoms still provide meaningful scope matching for
        // any realistic selector depth.
        let mut parts = [0; 8];
        let mut len = 0;
        for atom in s.split('.').filter(|a| !a.is_empty()) {
            let index = self.atom_to_index(atom);
            if let Some(part) = parts.get_mut(len) {
                *part = index;
                len += 1;
            }
        }
        pack_as_u16s(&parts[..len])
    }

    pub fn to_string(&self, scope: Scope) -> String {
        let mut s = String::new();
        for i in 0..8 {
            let atom_number = scope.atom_at(i);
            // println!("atom {} of {:x}-{:x} = {:x}",
            //     i, scope.a, scope.b, atom_number);
            if atom_number == 0 {
                break;
            }
            if i != 0 {
                s.push('.');
            }
            s.push_str(self.atom_str(atom_number));
        }
        s
    }

    fn atom_to_index(&mut self, atom: &str) -> usize {
        if let Some(index) = self.atom_index_map.get(atom) {
            return *index;
        }

        self.atoms.push(atom.to_owned());
        let index = self.atoms.len() - 1;
        self.atom_index_map.insert(atom.to_owned(), index);

        index
    }

    /// Return the string for an atom number returned by [`Scope::atom_at`]
    ///
    /// [`Scope::atom_at`]: struct.Scope.html#method.atom_at
    pub fn atom_str(&self, atom_number: u16) -> &str {
        &self.atoms[(atom_number - 1) as usize]
    }
}

impl Scope {
    /// Parses a `Scope` from a series of atoms separated by dot (`.`) characters
    ///
    /// Example: `Scope::new("meta.rails.controller")`
    ///
    /// # Errors
    ///
    /// `ParseScopeError::TooManyAtoms` once the repository holds 2^16-2 distinct atoms. A scope of more than 8 atoms keeps its first 8.
    pub fn new(s: &str) -> Result<Scope, ParseScopeError> {
        let mut repo = lock_global_scope_repo();
        repo.build(s.trim())
    }

    /// Gets the atom number at a given index.
    ///
    /// I can't think of any reason you'd find this useful. It is used internally for turning a
    /// scope back into a string.
    pub fn atom_at(self, index: usize) -> u16 {
        #[allow(clippy::panic)]
        // The below panic is too much of an edge-case for it to be worth propagating
        let shifted = if index < 4 {
            self.a >> ((3 - index) * 16)
        } else if index < 8 {
            self.b >> ((7 - index) * 16)
        } else {
            panic!("atom index out of bounds {:?}", index);
        };
        (shifted & 0xFFFF) as u16
    }

    #[inline]
    fn missing_atoms(self) -> u32 {
        let trail = if self.b == 0 {
            self.a.trailing_zeros() + 64
        } else {
            self.b.trailing_zeros()
        };
        trail / 16
    }

    /// Returns the number of atoms in the scope
    #[inline(always)]
    pub fn len(self) -> u32 {
        8 - self.missing_atoms()
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Returns a string representation of this scope
    ///
    /// This requires locking a global repo and shouldn't be done frequently.
    pub fn build_string(self) -> String {
        let repo = lock_global_scope_repo();
        repo.to_string(self)
    }

    /// Tests if this scope is a prefix of another scope. Note that the empty scope is always a
    /// prefix.
    ///
    /// This operation uses bitwise operations and is very fast
    /// # Examples
    ///
    /// ```
    /// use syntect::parsing::Scope;
    /// assert!( Scope::new("string").unwrap()
    ///         .is_prefix_of(Scope::new("string.quoted").unwrap()));
    /// assert!( Scope::new("string.quoted").unwrap()
    ///         .is_prefix_of(Scope::new("string.quoted").unwrap()));
    /// assert!( Scope::new("").unwrap()
    ///         .is_prefix_of(Scope::new("meta.rails.controller").unwrap()));
    /// assert!(!Scope::new("source.php").unwrap()
    ///         .is_prefix_of(Scope::new("source").unwrap()));
    /// assert!(!Scope::new("source.php").unwrap()
    ///         .is_prefix_of(Scope::new("source.ruby").unwrap()));
    /// assert!(!Scope::new("meta.php").unwrap()
    ///         .is_prefix_of(Scope::new("source.php").unwrap()));
    /// assert!(!Scope::new("meta.php").unwrap()
    ///         .is_prefix_of(Scope::new("source.php.wow").unwrap()));
    /// ```
    pub fn is_prefix_of(self, s: Scope) -> bool {
        let pref_missing = self.missing_atoms();

        // TODO: test optimization - use checked shl and then mult carry flag as int by -1
        let mask: (u64, u64) = if pref_missing == 8 {
            (0, 0)
        } else if pref_missing == 4 {
            (u64::MAX, 0)
        } else if pref_missing > 4 {
            (u64::MAX << ((pref_missing - 4) * 16), 0)
        } else {
            (u64::MAX, u64::MAX << (pref_missing * 16))
        };

        // xor to find the difference
        let ax = (self.a ^ s.a) & mask.0;
        let bx = (self.b ^ s.b) & mask.1;
        // println!("{:x}-{:x} is_pref {:x}-{:x}: missing {} mask {:x}-{:x} xor {:x}-{:x}",
        //     self.a, self.b, s.a, s.b, pref_missing, mask.0, mask.1, ax, bx);

        ax == 0 && bx == 0
    }
}

impl FromStr for Scope {
    type Err = ParseScopeError;

    fn from_str(s: &str) -> Result<Scope, ParseScopeError> {
        Scope::new(s)
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.build_string();
        write!(f, "{}", s)
    }
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.build_string();
        write!(f, "<{}>", s)
    }
}

impl Serialize for Scope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = self.build_string();
        serializer.serialize_str(&s)
    }
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ScopeVisitor;

        impl Visitor<'_> for ScopeVisitor {
            type Value = Scope;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Scope, E>
            where
                E: Error,
            {
                Scope::new(v).map_err(|e| Error::custom(format!("Invalid scope: {:?}", e)))
            }
        }

        deserializer.deserialize_str(ScopeVisitor)
    }
}

/// Wrapper to get around the fact Rust `f64` doesn't implement `Ord` and there is no non-NaN
/// float type
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct MatchPower(pub f64);

impl Eq for MatchPower {}

impl Ord for MatchPower {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.partial_cmp(&other.0).unwrap()
    }
}

impl PartialOrd for MatchPower {
    fn partial_cmp(&self, other: &MatchPower) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl ScopeStack {
    pub fn new() -> ScopeStack {
        ScopeStack {
            clear_stack: Vec::new(),
            scopes: Vec::new(),
        }
    }

    /// Note: creating a ScopeStack with this doesn't contain information
    /// on what to do when `clear_scopes` contexts end.
    pub fn from_vec(v: Vec<Scope>) -> ScopeStack {
        ScopeStack {
            clear_stack: Vec::new(),
            scopes: v,
        }
    }

    #[inline]
    pub fn push(&mut self, s: Scope) {
        self.scopes.push(s);
    }

    #[inline]
    pub fn pop(&mut self) {
        self.scopes.pop();
    }

    /// Modifies this stack according to the operation given
    ///
    /// Use this to create a stack from a `Vec` of changes given by the parser.
    ///
    /// # Errors
    ///
    /// `ScopeError::NoClearedScopesToRestore` for a `Restore` with nothing cleared.
    pub fn apply(&mut self, op: &ScopeStackOp) -> Result<(), ScopeError> {
        self.apply_with_hook(op, |_, _| {})
    }

    /// Modifies this stack according to the operation given and calls the hook for each basic operation.
    ///
    /// Like [`apply`] but calls `hook` for every basic modification (as defined by
    /// [`BasicScopeStackOp`]). Use this to do things only when the scope stack changes.
    ///
    /// [`apply`]: #method.apply
    /// [`BasicScopeStackOp`]: enum.BasicScopeStackOp.html
    ///
    /// # Errors
    ///
    /// `ScopeError::NoClearedScopesToRestore` for a `Restore` with nothing cleared.
    #[inline]
    pub fn apply_with_hook<F>(&mut self, op: &ScopeStackOp, mut hook: F) -> Result<(), ScopeError>
    where
        F: FnMut(BasicScopeStackOp, &[Scope]),
    {
        match *op {
            ScopeStackOp::Push(scope) => {
                self.scopes.push(scope);
                hook(BasicScopeStackOp::Push(scope), self.as_slice());
            }
            ScopeStackOp::Pop(count) => {
                for _ in 0..count {
                    self.scopes.pop();
                    hook(BasicScopeStackOp::Pop, self.as_slice());
                }
            }
            ScopeStackOp::Clear(amount) => {
                let cleared = match amount {
                    ClearAmount::TopN(n) => {
                        // don't try to clear more scopes than are on the stack
                        let to_leave = self.scopes.len() - min(n, self.scopes.len());
                        self.scopes.split_off(to_leave)
                    }
                    ClearAmount::All => {
                        let mut cleared = Vec::new();
                        mem::swap(&mut cleared, &mut self.scopes);
                        cleared
                    }
                };
                let clear_amount = cleared.len();
                self.clear_stack.push(cleared);
                for _ in 0..clear_amount {
                    hook(BasicScopeStackOp::Pop, self.as_slice());
                }
            }
            ScopeStackOp::Restore => match self.clear_stack.pop() {
                Some(ref mut to_push) => {
                    for s in to_push {
                        self.scopes.push(*s);
                        hook(BasicScopeStackOp::Push(*s), self.as_slice());
                    }
                }
                None => return Err(ScopeError::NoClearedScopesToRestore),
            },
            ScopeStackOp::Noop => (),
        }

        Ok(())
    }

    /// Prints out each scope in the stack separated by spaces
    /// and then a newline. Top of the stack at the end.
    pub fn debug_print(&self, repo: &ScopeRepository) {
        for s in &self.scopes {
            print!("{} ", repo.to_string(*s));
        }
        println!();
    }

    /// Returns the bottom `n` elements of the stack.
    ///
    /// Equivalent to `&scopes[0..n]` on a `Vec`
    pub fn bottom_n(&self, n: usize) -> &[Scope] {
        &self.scopes[0..n]
    }

    /// Return a slice of the scopes in this stack
    #[inline]
    pub fn as_slice(&self) -> &[Scope] {
        &self.scopes[..]
    }

    /// Return the height/length of this stack
    #[inline]
    pub fn len(&self) -> usize {
        self.scopes.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Checks if this stack as a selector matches the given stack, returning the match score if so
    ///
    /// Higher match scores indicate stronger matches. Scores are ordered according to the rules
    /// found at [https://manual.macromates.com/en/scope_selectors](https://manual.macromates.com/en/scope_selectors)
    ///
    /// It accomplishes this ordering through some floating point math ensuring deeper and longer
    /// matches matter. Unfortunately it is only guaranteed to return perfectly accurate results up
    /// to stack depths of 17, but it should be reasonably good even afterwards. TextMate has the
    /// exact same limitation, dunno about Sublime Text.
    ///
    /// # Examples
    /// ```
    /// use syntect::parsing::{ScopeStack, MatchPower};
    /// use std::str::FromStr;
    /// assert_eq!(ScopeStack::from_str("a.b c e.f").unwrap()
    ///     .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
    ///     Some(MatchPower(0o212u64 as f64)));
    /// assert_eq!(ScopeStack::from_str("a c.d.e").unwrap()
    ///     .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
    ///     None);
    /// ```
    ///
    /// Where the path can be found in the stack more than one way, the deepest
    /// way counts, as Sublime Text scores it: `a b` on `a b a b` is the second
    /// pair. A `>` in the path is the selector operator: see
    /// [`ScopeSelector`](crate::highlighting::ScopeSelector).
    pub fn does_match(&self, stack: &[Scope]) -> Option<MatchPower> {
        // An empty path is a match of score 1. `ScopeSelector` already
        // returns that and does not call through. This method is public.
        if self.scopes.is_empty() {
            return Some(MatchPower(0o1u64 as f64));
        }
        // Each scope as far down the stack as it can be, from the last: that
        // finds a match whenever there is one, and the deepest. A `>` matches
        // no scope a stack holds, so a path with one is asked again below
        // only when this fails, and a match pays nothing for it.
        let mut end = stack.len();
        let mut score = 0.0;
        for sel in self.scopes.iter().rev() {
            let Some(at) = stack[..end]
                .iter()
                .rposition(|scope| sel.is_prefix_of(*scope))
            else {
                let child = *CHILD;
                return match self.scopes.contains(&child) {
                    true => self.does_match_with_children(stack, child),
                    false => None,
                };
            };
            score += atoms_at(sel.len(), at);
            end = at;
        }
        Some(MatchPower(score))
    }

    /// [`does_match`](Self::does_match) for a path holding `>`.
    ///
    /// What each `>` means was asked of Sublime Text 4206 (`score_selector`):
    /// between two scopes, one step down the stack each — `a > > b` is `b`
    /// two below `a`; in front of the first, at least that many scopes above
    /// it; after the last, at least that many below it; alone, that many steps
    /// anywhere. Each step scores as one atom at the scope it steps onto.
    fn does_match_with_children(&self, stack: &[Scope], child: Scope) -> Option<MatchPower> {
        // Each scope of the path, with how many `>` stand in front of it.
        let mut elements: Vec<(Scope, usize)> = Vec::new();
        let mut run = 0;
        for &token in &self.scopes {
            if token == child {
                run += 1;
            } else {
                elements.push((token, run));
                run = 0;
            }
        }
        let trailing = run;
        let n = stack.len();
        let steps = |to: usize, count: usize| -> f64 {
            (to + 1 - count..=to).map(|depth| atoms_at(1, depth)).sum()
        };
        if elements.is_empty() {
            // Steps alone count where they are deepest.
            return (n > trailing).then(|| MatchPower(steps(n - 1, trailing)));
        }
        let m = elements.len();
        // `reach[i * n + p]`: the path up to element `i` fits with `i` at `p`.
        let mut reach = vec![false; m * n];
        for (i, &(scope, before)) in elements.iter().enumerate() {
            // Whether element `i - 1` fits somewhere above `p`.
            let mut above = false;
            for p in 0..n {
                reach[i * n + p] = scope.is_prefix_of(stack[p])
                    && match (i, before) {
                        (0, _) => p >= before,
                        (_, 0) => above,
                        (_, k) => p >= k && reach[(i - 1) * n + p - k],
                    };
                above |= i > 0 && reach[(i - 1) * n + p];
            }
        }
        // The deepest placement scores highest: the last element as far down
        // as the `>` after it leave room for, and each before it likewise.
        let mut p = (0..n.checked_sub(trailing)?)
            .rev()
            .find(|&p| reach[(m - 1) * n + p])?;
        let mut score = match trailing {
            0 => 0.0,
            k => steps(p + k, k),
        };
        for i in (0..m).rev() {
            let (scope, before) = elements[i];
            score += atoms_at(scope.len(), p);
            if before > 0 {
                score += steps(p, before);
            }
            if i == 0 {
                break;
            }
            p = match before {
                0 => (0..p).rev().find(|&q| reach[(i - 1) * n + q])?,
                k => p - k,
            };
        }
        Some(MatchPower(score))
    }
}

/// The selector operator `>`, held in a selector's path as a scope of its own:
/// what Sublime Text's build 4201 calls the child operator. No scope a parse
/// pushes is named `>`, so a stack never holds it.
pub(crate) static CHILD: LazyLock<Scope> =
    LazyLock::new(|| Scope::new(">").expect("`>` is a scope name of one atom"));

/// What `atoms` atoms of a selector matched at `depth` of a stack score:
/// `atoms << (ATOM_LEN_BITS * depth)` on an unsigned too large to have.
#[inline]
pub(crate) fn atoms_at(atoms: u32, depth: usize) -> f64 {
    f64::from(atoms) * f64::from(ATOM_LEN_BITS * (depth as u16)).exp2()
}

impl FromStr for ScopeStack {
    type Err = ParseScopeError;

    /// Parses a scope stack from a whitespace separated list of scopes.
    fn from_str(s: &str) -> Result<ScopeStack, ParseScopeError> {
        let mut scopes = Vec::new();
        for name in s.split_whitespace() {
            scopes.push(Scope::from_str(name)?)
        }
        Ok(ScopeStack::from_vec(scopes))
    }
}

impl fmt::Display for ScopeStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for s in &self.scopes {
            write!(f, "{} ", s)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misc() {
        // use std::mem;
        // use std::rc::{Rc};
        // use scope::*;
        // assert_eq!(8, mem::size_of::<Rc<Scope>>());
        // assert_eq!(Scope::new("source.php"), Scope::new("source.php"));
    }

    /// An empty selector is a real stack (`from_str("")`). `ScopeSelector`
    /// scores that as 1 and never calls this method. The method is public,
    /// so the same stack must not panic when asked directly.
    #[test]
    fn empty_scope_stack_does_match_does_not_panic() {
        let empty = ScopeStack::from_str("").unwrap();
        assert!(empty.is_empty());
        let target = ScopeStack::from_str("source.rust").unwrap();
        assert_eq!(
            empty.does_match(target.as_slice()),
            Some(MatchPower(0o1u64 as f64))
        );
        assert_eq!(empty.does_match(&[]), Some(MatchPower(0o1u64 as f64)));
    }

    /// An empty component of a scope name is not an atom, wherever it sits.
    ///
    /// Sublime Text ignores them all, which was asked of it rather than argued:
    /// four syntax-test assertions on one token scoped `keyword.foo.bar`, where
    /// the doubled dot in the middle, one at the front and one at the end all
    /// pass, and `keyword..zzz.bar` fails with "scope does not match" — which is
    /// what says the selector is being evaluated rather than waved through.
    ///
    /// `syntax_test_java.java` asks for `meta.annotation..identifier.java` nine
    /// times, and it looks exactly like a typo in the test file until ST is
    /// asked.
    #[test]
    fn an_empty_component_of_a_scope_name_is_not_an_atom() {
        let mut repo = ScopeRepository::new();
        let plain = repo.build("keyword.foo.bar").unwrap();
        for spelling in [
            "keyword..foo.bar",
            ".keyword.foo.bar",
            "keyword.foo.bar..",
            ".keyword..foo..bar.",
        ] {
            assert_eq!(
                repo.build(spelling).unwrap(),
                plain,
                "{} is a different scope from keyword.foo.bar",
                spelling
            );
        }
        assert_ne!(
            repo.build("keyword..zzz.bar").unwrap(),
            plain,
            "dropping the empty components dropped the difference too"
        );
    }
    #[test]
    fn repo_works() {
        let mut repo = ScopeRepository::new();
        assert_eq!(
            repo.build("source.php").unwrap(),
            repo.build("source.php").unwrap()
        );
        assert_eq!(
            repo.build("source.php.wow.hi.bob.troll.clock.5").unwrap(),
            repo.build("source.php.wow.hi.bob.troll.clock.5").unwrap()
        );
        assert_eq!(repo.build("").unwrap(), repo.build("").unwrap());
        let s1 = repo.build("").unwrap();
        assert_eq!(repo.to_string(s1), "");
        let s2 = repo.build("source.php.wow").unwrap();
        assert_eq!(repo.to_string(s2), "source.php.wow");
        assert!(repo.build("source.php").unwrap() != repo.build("source.perl").unwrap());
        assert!(repo.build("source.php").unwrap() != repo.build("source.php.wagon").unwrap());
        assert_eq!(
            repo.build("comment.line.").unwrap(),
            repo.build("comment.line").unwrap()
        );
    }

    #[test]
    fn global_repo_works() {
        use std::str::FromStr;
        assert_eq!(
            Scope::new("source.php").unwrap(),
            Scope::new("source.php").unwrap()
        );
        assert!(Scope::from_str("1.2.3.4.5.6.7.8").is_ok());
        // Scopes with >8 atoms are silently truncated to 8 rather than
        // rejected, so a 9-atom scope succeeds and compares equal to
        // its 8-atom prefix.
        let nine = Scope::from_str("1.2.3.4.5.6.7.8.9").unwrap();
        let eight = Scope::from_str("1.2.3.4.5.6.7.8").unwrap();
        assert_eq!(nine, eight);
    }

    #[test]
    fn prefixes_work() {
        assert!(Scope::new("1.2.3.4.5.6.7.8")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5.6.7.8").unwrap()));
        assert!(Scope::new("1.2.3.4.5.6")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5.6.7.8").unwrap()));
        assert!(Scope::new("1.2.3.4")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5.6.7.8").unwrap()));
        assert!(!Scope::new("1.2.3.4.5.6.a")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5.6.7.8").unwrap()));
        assert!(!Scope::new("1.2.a.4.5.6.7")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5.6.7.8").unwrap()));
        assert!(!Scope::new("1.2.a.4.5.6.7")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5").unwrap()));
        assert!(!Scope::new("1.2.a")
            .unwrap()
            .is_prefix_of(Scope::new("1.2.3.4.5.6.7.8").unwrap()));
    }

    #[test]
    fn matching_works() {
        use std::str::FromStr;
        assert_eq!(
            ScopeStack::from_str("string")
                .unwrap()
                .does_match(ScopeStack::from_str("string.quoted").unwrap().as_slice()),
            Some(MatchPower(0o1u64 as f64))
        );
        assert_eq!(
            ScopeStack::from_str("source")
                .unwrap()
                .does_match(ScopeStack::from_str("string.quoted").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeStack::from_str("a.b e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
            Some(MatchPower(0o202u64 as f64))
        );
        assert_eq!(
            ScopeStack::from_str("c e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
            Some(MatchPower(0o210u64 as f64))
        );
        assert_eq!(
            ScopeStack::from_str("c.d e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
            Some(MatchPower(0o220u64 as f64))
        );
        assert_eq!(
            ScopeStack::from_str("a.b c e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
            Some(MatchPower(0o212u64 as f64))
        );
        assert_eq!(
            ScopeStack::from_str("a c.d")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
            Some(MatchPower(0o021u64 as f64))
        );
        assert_eq!(
            ScopeStack::from_str("a c.d.e")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f.g").unwrap().as_slice()),
            None
        );
    }

    #[test]
    fn a_panic_with_the_repository_held_leaves_it_usable() {
        let held = std::panic::catch_unwind(|| with_scope_repo(|_| panic!("a caller's own")));
        assert!(held.is_err());
        assert!(Scope::new("still.here").is_ok());
    }

    #[test]
    fn a_scope_keeps_its_first_eight_atoms() {
        let scope = Scope::new("a.b.c.d.e.f.g.h.i").unwrap();
        assert_eq!(scope.build_string(), "a.b.c.d.e.f.g.h");
    }
}
