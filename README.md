# dv

An experimental Nix derivation compiler. 8–87x faster than Nix + nixpkgs, and 1.8–17x
faster than Nix + repkgs.

Packages are written in Starlark, and dv compiles them to ordinary Nix store derivations
(`.drv` files) that the Nix daemon builds as usual. It does not run Nix code, so existing package
sets have to be rewritten in Starlark.

[dvpkgs](https://github.com/joshheinrichs/dvpkgs) is such a rewrite of
[repkgs](https://github.com/Mic92/repkgs). Its `.drv` files are byte-identical to the ones
`nix-instantiate` produces from repkgs.

## At a glance

Measured as the time to evaluate packages to their `.drv` files:

- **vs Nix + nixpkgs**, the same 177 packages: 8x for a single package (jq), 66x for all 177,
  87x with dv's cache. Much of this is repkgs' design rather than dv: nixpkgs' versions of the
  same packages have 8–20x larger build graphs. Per derivation, dv is 2–3.3x faster.
- **vs Nix + repkgs**, the identical `.drv` files: 1.8x on one thread, up to 8x on all cores,
  up to 17x with dv's cache. The gains grow with the size of the package set.

## What Starlark gives a package set

- **Frozen values, parallel for free.** A Starlark module freezes once it is loaded. Threads
  share it without locks, so packages evaluate in parallel on every core. Nix values are thunks
  that any thread may be forcing at the same time.
- **A cache that knows what each package read.** Loads are explicit and evaluation is
  deterministic. dv records every file, directory and dependency a package reads, and skips the
  package next time if none of it changed. Editing one package re-evaluates that package, and
  its dependents only if its result changed.
- **Strict by default, lazy where asked.** Only the package set itself is lazy (`lazy_attrs`).
  Everything else is a plain value, computed where it is written, with no thunk behind it.
- **Fixpoints without overlays.** A package set refers to itself by being rebuilt with the same
  arguments, which gives back the same set. There is no `self`/`super` and no infinite
  recursion through it.
- **Hermetic, and familiar.** Starlark is a Python dialect with no I/O, no clock and no mutable globals. A
  package file can only read what dv's builtins hand it, and those reads are what the cache
  tracks.

See [docs/design.md](docs/design.md) for how each of these works.

## Speed

### Against repkgs and nixpkgs

Evaluating a package to its `.drv` path evaluates its whole build graph: every dependency,
source and bootstrap stage is a derivation of its own. The same package names have much larger
graphs in nixpkgs than in repkgs, so the derivation count is part of each row, and the time per
derivation is the like-for-like figure.

The 177 packages that repkgs and nixpkgs both have, paired by repkgs'
[bench/eval.nix](https://github.com/Mic92/repkgs/blob/main/bench/eval.nix):

| | evaluator | derivations | time | per derivation | peak memory |
|---|---|---|---|---|---|
| nixpkgs | Nix 2.35 | 8,839 | 1.43s | 162µs | 662MB |
| repkgs | Nix 2.35 | 440 | 62ms | 141µs | 69MB |
| dvpkgs | dv, one thread | 440 | 35ms | 79µs | 57MB |
| dvpkgs | dv, all cores | 440 | 22ms | 49µs | 135MB |
| dvpkgs | dv, cached | 440 | 16ms | 37µs | 72MB |

jq alone:

| | evaluator | derivations | time | peak memory |
|---|---|---|---|---|
| nixpkgs | Nix 2.35 | 636 | 105ms | 132MB |
| repkgs | Nix 2.35 | 76 | 32ms | 62MB |
| dvpkgs | dv | 76 | 13ms | 38MB |

For one package, startup and the shared toolchain dominate, so time per derivation means little
there. nixpkgs' 8,839 derivations include 564 for its stdenv; the rest are the packages' own
dependencies. Per derivation, Nix costs about the same on either set; repkgs is cheaper to
evaluate because its packages need fewer derivations.
[repkgs/docs/eval.md](https://github.com/Mic92/repkgs/blob/main/docs/eval.md) covers the
caveats in more detail.

### At scale

Every package of a 10,199-package set: repkgs/dvpkgs plus 10,000 variants of jq, each in its
own package file ([bench/synthetic](bench/synthetic)). dv and Nix are checked to give the same
paths before timing.

```mermaid
xychart-beta
    title "10,199 packages to .drv paths (ms, lower is better)"
    x-axis ["Nix", "Det. Nix ×16", "iets ×1", "iets ×8", "iets warm", "iets edited", "dv ×1", "dv ×16", "dv warm", "dv edited"]
    y-axis "ms" 0 --> 1200
    bar [1050, 270, 541, 188, 9, 206, 610, 134, 62, 62]
```

| | threads | cold | warm, nothing changed | after editing one package | peak memory, cold |
|---|---|---|---|---|---|
| repkgs, Nix 2.35 | 1 | 1.05s | | | 279MB |
| repkgs, Determinate Nix 3.23 | 16 | 0.27s | | | ~420MB |
| repkgs, [iets](https://github.com/numtide/iets) 0.2 | 1 | 0.54s | | | 254MB |
| repkgs, iets 0.2 | 8 | 0.19s | 9ms | 206ms | 604MB |
| dvpkgs, dv | 1 | 0.61s | | | 306MB |
| dvpkgs, dv | 16 | 0.13s | 62ms | 62ms | 381MB |

- **Determinate Nix** evaluates in parallel (`--eval-cores`, `nix eval --json`). It scales
  about 4x on 8 cores but has no cache, so every run is a cold run.
- **iets** is a Nix evaluator in Rust. On one core it is faster than dv. It is fastest at 8
  workers and slower at 16.
- **iets's cache** is one entry for the whole evaluation. It checks each file it read with
  `lstat` and rehashes only on a metadata change, which makes a run with nothing changed
  cost 9ms. After an edit the entry is invalid and everything is evaluated again.
- **dv's cache** has one entry per package and rehashes content to validate it. It is slower
  when nothing changed, but after an edit it evaluates only that package.
- iets and Nix agree on 10,166 of the 10,199 paths. The other 33 use `builder-rpc-v0`.
  For those, iets follows [NixOS/nix#16459](https://github.com/NixOS/nix/pull/16459), which
  repkgs is written for, and leaves the outputs out of the environment. Nix 2.35 and dv do
  not.
- repkgs builds its package list serially. About 100ms of that is 10k `builtins.pathExists`
  checks, which don't speed up with threads, even under `builtins.parallel`.

### Method

Every run evaluates read-only to `.drv` paths, writing nothing to the store. Times are the mean
of 5 runs. [bench/scale](bench/scale) runs the Nix and dv side of the 10,199-package set.
nixpkgs is the revision repkgs pins,
[02f5696](https://github.com/NixOS/nixpkgs/commit/02f5696b0e6097e589076d886b317b83ff0437d7),
with no overlays. Memory is peak RSS from GNU time. Machine: AMD Ryzen 7 9800X3D (8 cores, 16
threads).

## Findings

Nix evaluation can be fast. iets evaluates repkgs 2x faster than Nix on one core, faster than
dv evaluates the same packages in Starlark, and caches a whole evaluation down to 9ms. A
faster evaluator, a new language included, is worth about 2x on one core. dv's design adds
better scaling across cores and per-package caching, which make an edit cheap. That is useful,
but it is not the order of magnitude.

The order of magnitude is in the package set. For the same 177 packages, nixpkgs makes Nix
evaluate 8,839 derivations; repkgs makes it evaluate 440. Per derivation, Nix costs about the
same on both. nixpkgs is slow to evaluate because its packages pull in large build graphs,
not because Nix is slow. Simplifying those graphs gains more than any evaluator can.
