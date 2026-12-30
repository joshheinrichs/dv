# dv

An experimental Nix derivation compiler. 11–137x faster than Nix + nixpkgs, 1.9–23x faster
than Nix + repkgs. Memory usage stays ~flat on large sets, without process restarts: it evaluates
a million synthetic packages in 14 seconds, in one process that stays under 4GB.

Packages are written in Starlark, and dv compiles them to ordinary Nix store derivations
(`.drv` files) that the Nix daemon builds as usual. It does not run Nix code, so existing package
sets have to be rewritten in Starlark.

[dvpkgs](https://github.com/joshheinrichs/dvpkgs) is such a rewrite of
[repkgs](https://github.com/Mic92/repkgs). Its `.drv` files are byte-identical to the ones
`nix-instantiate` produces from repkgs.

## At a glance

Measured as the time to evaluate packages to their `.drv` files:

- **vs Nix + nixpkgs**, the same 177 packages: 11x for a single package (jq), 86x for all 177,
  137x with dv's cache. Much of this is repkgs' design rather than dv: nixpkgs' versions of the
  same packages have 8–20x larger build graphs. Per derivation, dv is 2.6–4.3x faster.
- **vs Nix + repkgs**, the identical `.drv` files: 1.9x on one thread, up to 10x on all cores,
  up to 23x with dv's cache. The last two grow with the size of the package set.
- **Memory**: ~flat, under a cap of 4GB unless `--max-memory` says otherwise. dv frees a
  package's heap once it is evaluated, and near the cap it also drops finished results. If one
  is needed again, it is evaluated again: 14 extra evaluations for the million packages.
  `nix-eval-jobs` and `iets eval-jobs` stay within memory by restarting their workers, which
  start over with nothing evaluated. On the same memory,
  [iets](https://github.com/numtide/iets) takes 2.6x as long.

## What Starlark gives a package set

- **Frozen values, parallel for free.** A Starlark module freezes once it is loaded. Threads
  share it without locks, so packages evaluate in parallel on every core. Nix values are thunks
  that any thread may be forcing at the same time.
- **An evaluation graph that can be thrown away.** Each package is evaluated in a heap of its
  own, to a plain value with no thunk pointing back into it. Once it is done, dv drops the
  whole heap, with nothing to trace. The result can go too, since the package's name and
  arguments are enough to make it again. Bazel, which also runs Starlark, does something
  similar when its heap passes `--skyframe_high_water_mark_threshold`. In Nix, any value can
  hold thunks into the rest of the graph, and the package set still reaches every package it
  has evaluated. Nix has to garbage collect, which frees only what nothing reaches. iets has to
  start a new process.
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
| dvpkgs | dv, one thread | 440 | 28ms | 63µs | 54MB |
| dvpkgs | dv, all cores | 440 | 17ms | 38µs | 135MB |
| dvpkgs | dv, cached | 440 | 10ms | 24µs | 73MB |

jq alone:

| | evaluator | derivations | time | peak memory |
|---|---|---|---|---|
| nixpkgs | Nix 2.35 | 636 | 105ms | 132MB |
| repkgs | Nix 2.35 | 76 | 32ms | 62MB |
| dvpkgs | dv | 76 | 9ms | 38MB |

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
    bar [1050, 270, 430, 109, 7, 129, 539, 100, 46, 47]
```

| | threads | cold | warm, nothing changed | after editing one package | peak memory, cold |
|---|---|---|---|---|---|
| repkgs, Nix 2.35 | 1 | 1.05s | | | 279MB |
| repkgs, Determinate Nix 3.23 | 16 | 0.27s | | | ~420MB |
| repkgs, iets 0.5.1 | 1 | 0.43s | | | 243MB |
| repkgs, iets 0.5.1 | 8 | 0.11s | 7ms | 129ms | 487MB |
| dvpkgs, dv | 1 | 0.54s | | | 130MB |
| dvpkgs, dv | 8 | 0.11s | | | 179MB |
| dvpkgs, dv | 16 | 0.10s | 46ms | 47ms | 209MB |

- **Determinate Nix** evaluates in parallel (`--eval-cores`, `nix eval --json`). It scales
  about 4x on 8 cores but has no cache, so every run is a cold run.
- **iets** is a Nix evaluator in Rust. On one core it is faster than dv, and on 8 it is as
  fast. It gains nothing from 16.
- **iets's cache** is one entry for the whole evaluation. It checks each file it read with
  `lstat` and rehashes only on a metadata change, which makes a run with nothing changed
  cost 7ms. After an edit the entry is invalid and everything is evaluated again.
- **dv's cache** has one entry per package and rehashes content to validate it. It is slower
  when nothing changed, but after an edit it evaluates only that package.
- iets and Nix agree on 10,166 of the 10,199 paths. The other 33 use `builder-rpc-v0`.
  For those, iets follows [NixOS/nix#16459](https://github.com/NixOS/nix/pull/16459), which
  repkgs is written for, and leaves the outputs out of the environment. Nix 2.35 and dv do
  not.
- repkgs builds its package list serially. In Nix, about 100ms of that is 10k
  `builtins.pathExists` checks, which don't speed up with threads, even under `builtins.parallel`.

### As the set grows

The same set with 10 and 100 times as many variants, cold, on 8 threads:

| packages | dv | peak memory | iets 0.5.1 | peak memory |
|---|---|---|---|---|
| 10,199 | 0.11s | 179MB | 0.11s | 487MB |
| 100,199 | 1.1s | 640MB | 1.5s | 2.3GB |
| 1,000,199 | 14s | 3.5GB | 36s, seven processes in turn | 3.5GB each |

- **dv** has its default cap of 4GB here, and starts dropping results at 3.5GB. Until then it
  keeps each package's result and the inputs, output names and hash of its derivations, about 6KB
  per package. With `--max-memory 1G` the million packages take 13s and 1.2GB, of which about half
  is for listing their names. With no cap they take 13s and 6.5GB. The output is the same each time.
- **iets** frees nothing until it exits. In one process, a million packages would take about
  20GB, going by the smaller sets. To use no more memory than dv, it runs here as seven processes,
  one after the other, each with 8 threads and a seventh of the packages. Each evaluates what the
  packages share again, and lists the whole set again.

### Method

Every run evaluates read-only to `.drv` paths, writing nothing to the store. Times are the mean
of at least 5 runs, or of at least 2 for the sets above 10,199 packages, with the package files
already in the page cache. The edit changes a configure flag of one jq variant.
[bench/scale](bench/scale) runs the Nix and dv side of the 10,199-package set. iets runs as
`iets eval`, and for the larger sets as `iets eval-jobs --no-instantiate --max-memory-size 0`,
which is faster there; the seven processes are `--chunks 7 --chunk-depth 1`. Their time varied
the most, from 36s to 55s with one run at 128s, and the table has the mean of the best two of four.
nixpkgs is the revision repkgs pins,
[02f5696](https://github.com/NixOS/nixpkgs/commit/02f5696b0e6097e589076d886b317b83ff0437d7),
with no overlays. Memory is peak RSS from GNU time. Machine: AMD Ryzen 7 9800X3D (8 cores, 16
threads).

## Findings

Nix evaluation can be fast. iets evaluates repkgs 2.4x faster than Nix on one core, faster than
dv evaluates the same packages in Starlark. It scales across cores as well as dv, and caches a
whole evaluation down to 7ms. A faster evaluator, a new language included, is worth about 2x on
one core. dv's design adds per-package caching, which makes an edit cheap, and gets through
large sets in ~flat memory. That is useful, but it is not the order of magnitude.

The order of magnitude is in the package set. For the same 177 packages, nixpkgs makes Nix
evaluate 8,839 derivations; repkgs makes it evaluate 440. Per derivation, Nix costs about the
same on both. nixpkgs is slow to evaluate because its packages pull in large build graphs,
not because Nix is slow. Simplifying those graphs gains more than any evaluator can.
