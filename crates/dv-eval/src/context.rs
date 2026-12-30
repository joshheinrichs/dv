//! String context, recovered by scanning: every store object dv creates is registered here,
//! and `derivation()` finds the ones its attributes mention (docs/design.md).

use dv_store::path::{HASH_LEN, STORE_DIR};
use dv_store::{Derivation, HashModulo, InputNode, StorePath};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, RwLock};

/// How a string that mentions a store object depends on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ctx {
    /// A source or other plain store path: `inputSrcs`.
    Opaque(StorePath),
    /// Output `outputs.last()` of the derivation that output `outputs[..n-1]` of `drv` is
    /// (dynamic derivations); just `[out]` for an ordinary output.
    Built { drv: StorePath, outputs: Vec<String> },
    /// A `.drv` path itself: its whole closure (`drvPath` context).
    Deep(StorePath),
}

/// What `derivation()` collected from its attributes.
#[derive(Default, Debug)]
pub struct Collected {
    pub srcs: BTreeSet<StorePath>,
    pub drvs: BTreeMap<StorePath, InputNode>,
    pub deep: BTreeSet<StorePath>,
}

impl Collected {
    pub fn add(&mut self, c: &Ctx) {
        match c {
            Ctx::Opaque(p) => {
                self.srcs.insert(p.clone());
            }
            Ctx::Deep(p) => {
                self.deep.insert(p.clone());
            }
            Ctx::Built { drv, outputs } => {
                let (last, path) = outputs.split_last().expect("an output");
                let mut node = self.drvs.entry(drv.clone()).or_default();
                for o in path {
                    node = node.children.entry(o.clone()).or_default();
                }
                node.outputs.insert(last.clone());
            }
        }
    }
}

const PLACEHOLDER_LEN: usize = 52;

/// A registry key held inline: a store path's hash part or a placeholder's digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    b: [u8; PLACEHOLDER_LEN],
    len: u8,
}

impl Key {
    fn new(s: &str) -> Key {
        let mut b = [0; PLACEHOLDER_LEN];
        b[..s.len()].copy_from_slice(s.as_bytes());
        Key { b, len: s.len() as u8 }
    }

    pub fn of_path(p: &StorePath) -> Key {
        Key::new(p.hash_part())
    }

    /// `p` is the rendered placeholder, `/<52 × nix32>`.
    pub fn of_placeholder(p: &str) -> Key {
        Key::new(&p[1..])
    }
}

fn is_nix32(c: u8) -> bool {
    matches!(c, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z')
}

/// What other derivations can need of one this run made. Not its text: that is most of the memory
/// a run would hold, and goes to the cache or `--dump` as soon as it is written.
#[derive(Debug)]
pub struct Made {
    pub srcs: Box<[StorePath]>,
    pub drvs: Box<[StorePath]>,
    pub outputs: Box<[String]>,
    pub modulo: HashModulo,
}

/// Where derivations not made in this run come from (the cache).
pub type DrvLoader = Box<dyn Fn(&StorePath) -> Option<Derivation> + Send + Sync>;

/// A store object or placeholder dv knows.
struct Known {
    ctx: Ctx,
    /// of a `.drv` this run made
    made: Option<Arc<Made>>,
    /// how often it was added, less how often that was taken back
    uses: u32,
}

#[derive(Default)]
struct Keys {
    /// by store path hash part, or placeholder digest
    known: HashMap<Key, Known>,
    /// hashes of the keys taken back ([`Registry::forget`])
    forgotten: HashSet<u64>,
    /// how many derivations this run made
    made: usize,
}

fn short(k: &Key) -> u64 {
    std::hash::BuildHasher::hash_one(&rustc_hash::FxBuildHasher, k)
}

#[derive(Default)]
pub struct Registry {
    keys: RwLock<Keys>,
    /// derivations loaded from the cache
    drvs: RwLock<HashMap<StorePath, Arc<Derivation>>>,
    pub loader: OnceLock<DrvLoader>,
    /// derivations of this run that came from the cache, not loaded until something needs them
    cached: std::sync::Mutex<std::collections::BTreeSet<StorePath>>,
}

impl Registry {
    /// Know `entries`, with what this run made of those that are `.drv`s it made.
    pub fn add(&self, entries: Vec<(Key, Ctx, Option<Arc<Made>>)>) {
        let keys = &mut *self.keys.write().unwrap();
        for (key, ctx, made) in entries {
            let seen = !keys.forgotten.is_empty() && keys.forgotten.remove(&short(&key));
            let k = keys.known.entry(key).or_insert_with(|| Known { ctx: ctx.clone(), made: None, uses: 0 });
            if made.is_some() {
                keys.made += usize::from(k.made.is_none() && !seen);
                k.made = made;
            }
            k.ctx = ctx;
            k.uses += 1;
        }
    }

    /// Take back one adding of each of `keys`: nothing that is left mentions what only they made
    /// known. Should a string do so after all, that is an error ([`Registry::each_in`]): the
    /// derivation it goes into would lack an input.
    pub fn forget<'k>(&self, forget: impl IntoIterator<Item = &'k Key>) {
        let keys = &mut *self.keys.write().unwrap();
        for key in forget {
            let k = keys.known.get_mut(key).expect("a known key");
            k.uses -= 1;
            if k.uses == 0 {
                keys.known.remove(key);
                keys.forgotten.insert(short(key));
            }
        }
    }

    /// Entries as [`Registry::entries_in`] returned them. Returns their keys.
    pub fn insert(&self, entries: Vec<(String, Ctx)>) -> anyhow::Result<Vec<Key>> {
        for (key, _) in &entries {
            anyhow::ensure!(key.len() == HASH_LEN || key.len() == PLACEHOLDER_LEN, "bad registry key {key}");
        }
        let entries: Vec<_> = entries.into_iter().map(|(k, ctx)| (Key::new(&k), ctx, None)).collect();
        let keys = entries.iter().map(|(k, ..)| *k).collect();
        self.add(entries);
        Ok(keys)
    }

    pub fn has_drv(&self, path: &StorePath) -> bool {
        self.made(path).is_some() || self.drvs.read().unwrap().contains_key(path)
    }

    pub fn made(&self, path: &StorePath) -> Option<Arc<Made>> {
        self.keys.read().unwrap().known.get(&Key::of_path(path))?.made.clone()
    }

    /// A derivation of this run that the cache holds: loaded when needed ([`Registry::drv`]).
    pub fn note_cached(&self, path: &StorePath) {
        self.cached.lock().unwrap().insert(path.clone());
    }

    /// Drop the loaded derivations: they can be loaded again.
    pub fn unload(&self) {
        self.drvs.write().unwrap().clear();
    }

    /// A derivation the loader has.
    pub fn drv(&self, path: &StorePath) -> Option<Arc<Derivation>> {
        if let Some(d) = self.drvs.read().unwrap().get(path) {
            return Some(d.clone());
        }
        let d = Arc::new(self.loader.get()?(path)?);
        self.drvs.write().unwrap().insert(path.clone(), d.clone());
        Some(d)
    }

    fn each_in(&self, s: &str, mut f: impl FnMut(&str, &Ctx)) {
        let b = s.as_bytes();
        let keys = self.keys.read().unwrap();
        let get = |key: &str| {
            let k = Key::new(key);
            let known = keys.known.get(&k);
            assert!(known.is_some() || !keys.forgotten.contains(&short(&k)), "{s:?} mentions {key}, which was forgotten to save memory: a bug in dv (--max-memory 0 avoids it)");
            known.map(|k| &k.ctx)
        };
        let mut i = 0;
        while let Some(off) = memchr::memchr(b'/', &b[i..]) {
            let at = i + off;
            let rest = &b[at..];
            if rest.starts_with(STORE_DIR.as_bytes()) && rest.get(STORE_DIR.len()) == Some(&b'/') {
                let h = at + STORE_DIR.len() + 1;
                if let Some(hash) = s.get(h..h + HASH_LEN)
                    && let Some(c) = get(hash)
                {
                    f(hash, c);
                }
                i = h;
                continue;
            }
            let p = at + 1;
            if b.len() >= p + PLACEHOLDER_LEN
                && b[p..p + PLACEHOLDER_LEN].iter().all(|&c| is_nix32(c))
                && let Some(c) = get(&s[p..p + PLACEHOLDER_LEN])
            {
                f(&s[p..p + PLACEHOLDER_LEN], c);
                i = p + PLACEHOLDER_LEN;
                continue;
            }
            i = p;
        }
    }

    /// Every registered store object or placeholder `s` mentions.
    pub fn scan(&self, s: &str, into: &mut Collected) {
        self.each_in(s, |_, c| into.add(c));
    }

    /// The registry entries `s` mentions, to replay when `s` is loaded from the cache.
    pub fn entries_in(&self, s: &str, out: &mut Vec<(String, Ctx)>) {
        self.each_in(s, |k, c| out.push((k.to_string(), c.clone())));
    }
}

impl Registry {
    /// How many derivations this run has, without loading cached ones.
    pub fn count(&self) -> usize {
        let made = self.keys.read().unwrap().made;
        made + self.cached.lock().unwrap().iter().filter(|p| self.made(p).is_none()).count()
    }

    /// The derivations of this run that came from the cache.
    pub fn from_cache(&self) -> Vec<(StorePath, Arc<Derivation>)> {
        let paths: Vec<StorePath> = self.cached.lock().unwrap().iter().filter(|p| self.made(p).is_none()).cloned().collect();
        paths.into_iter().filter_map(|p| self.drv(&p).map(|d| (p, d))).collect()
    }
}
