#!/bin/bash
# Standalone autocorrect corpus & regression check (no GTK/Wayland required).
# Compiles src/autocorrect/ with rustc + libhunspell-1.7 and checks:
#   1. tests/autocorrect/corpus.txt (typos, names, code, URLs, British spellings)
#   2. Built-in unit tests for British/triple-l/code/glued-pair handling
#   3. Keystroke latency summary (fails if median > 25 ms)
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC="$ROOT/src/autocorrect"
WORDS="${SQUEEKBOARD_WORDS_DIR:-$ROOT/data/words}"
CORPUS="${1:-$ROOT/tests/autocorrect/corpus.txt}"

# Prefer user cache / explicit WORK dir rather than /tmp
WORK_BASE="${WORK:-${XDG_CACHE_HOME:-$HOME/.cache}}"
mkdir -p "$WORK_BASE"
TMP=$(mktemp -d "$WORK_BASE/squeekboard-ac-check.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

RUNNER="$TMP/ac_check.rs"
BIN="$TMP/ac_check"

python3 - "$SRC" "$RUNNER" <<'PY'
import os, sys

src, out = sys.argv[1:3]
mod_rs = open(os.path.join(src, "mod.rs"), encoding="utf8").read()
i = mod_rs.index("pub fn split_tail")
split_fn = mod_rs[i:mod_rs.index("\n}\n", i) + 3]

mods = "\n".join(
    f'#[path = "{os.path.join(src, f)}"] pub mod {f[:-3]};'
    for f in sorted(os.listdir(src))
    if f.endswith(".rs") and f not in ("mod.rs", "tapped.rs")
)

code = f"""#![allow(dead_code)]
mod sms_code {{
    #[derive(Debug, Clone, PartialEq)]
    pub struct Code;
    impl Code {{ pub fn label(&self) -> String {{ String::new() }} }}
}}
mod copied {{
    #[derive(Debug, Clone, PartialEq)]
    pub struct Copied;
    impl Copied {{ pub fn label(&self) -> String {{ String::new() }} }}
}}
mod autocorrect {{
{mods}
{split_fn}
}}

use autocorrect::{{engine::*, hunspell::Hunspell, pairs, split_tail}};
use std::time::Instant;

fn read(dir: &str, name: &str) -> String {{
    std::fs::read_to_string(format!("{{}}/{{}}.txt", dir, name)).unwrap_or_default()
}}

fn fix(e: &Engine, text: &str) -> Option<String> {{
    let (before, tail) = match text.rfind(' ') {{
        Some(i) => (&text[..i + 1], &text[i + 1..]),
        None => ("", text),
    }};
    let (word, token) = split_tail(tail);
    e.correction(word, &Context {{
        token,
        before: Some(before),
        taps: &[],
        own_capital: false,
        prev: pairs::previous(before),
    }})
}}

fn main() {{
    let args: Vec<String> = std::env::args().collect();
    let words_dir = &args[1];
    let corpus_path = &args[2];

    let mut lex = Lexicon::parse(&read(words_dir, "en"));
    lex.add_rarer(&read(words_dir, "more"));
    let speller = Hunspell::find("en_US").map(|h| Box::new(h) as Box<dyn Speller>);
    if speller.is_none() {{
        eprintln!("ERROR: hunspell en_US dictionary not found (set SQUEEKBOARD_HUNSPELL_DIR)");
        std::process::exit(2);
    }}
    let mut e = Engine::new(lex, speller, Personal::load(None));
    e.pairs = pairs::Pairs::parse(read(words_dir, "pairs"));
    e.triples = pairs::Pairs::parse(read(words_dir, "triples"));

    let corpus = std::fs::read_to_string(corpus_path).expect("read corpus");
    let mut fails = Vec::new();
    let mut n = 0usize;
    let mut changed_right = 0usize;
    let mut right_n = 0usize;
    let mut fixed_typo = 0usize;
    let mut typo_n = 0usize;
    let mut times_ms = Vec::new();
    let mut section = String::from("general");

    for line in corpus.lines() {{
        let line = line.trim_end();
        if line.is_empty() {{ continue; }}
        if line.starts_with('#') {{
            section = line.trim_start_matches('#').trim().to_string();
            continue;
        }}
        let (input, expect) = line.split_once(" -> ").expect("corpus line: input -> expected|=");
        n += 1;
        let t0 = Instant::now();
        let got = fix(&e, input);
        times_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        let ok = match expect {{
            "=" => {{
                right_n += 1;
                if got.is_some() {{ changed_right += 1; }}
                got.is_none()
            }}
            exp => {{
                typo_n += 1;
                if got.as_deref() == Some(exp) {{ fixed_typo += 1; }}
                got.as_deref() == Some(exp)
            }}
        }};
        if !ok {{
            fails.push(format!("[{{}}] {{:?}} -> expected {{}} got {{:?}}", section, input, expect, got));
        }}
    }}

    times_ms.sort_by(|a, b| a.total_cmp(b));
    let med = times_ms[times_ms.len() / 2];
    let p99 = times_ms[(times_ms.len() * 99) / 100];
    let worst = times_ms[times_ms.len() - 1];

    println!("autocorrect corpus: {{}}/{{}} passed", n - fails.len(), n);
    println!("  typos fixed:       {{}}/{{}} ({{:.1}} %)", fixed_typo, typo_n, 100.0 * fixed_typo as f64 / typo_n.max(1) as f64);
    println!("  right kept intact: {{}}/{{}} ({{:.2}} %, {{}} changed)", right_n - changed_right, right_n, 100.0 * (right_n - changed_right) as f64 / right_n.max(1) as f64, changed_right);
    println!("  latency/word:      median {{:.2}} ms, p99 {{:.2}} ms, worst {{:.2}} ms", med, p99, worst);

    if !fails.is_empty() {{
        eprintln!("\\nFAILURES ({{}}):", fails.len());
        for f in &fails {{ eprintln!("  {{}}", f); }}
        std::process::exit(1);
    }}
    if med > 25.0 {{
        eprintln!("ERROR: median latency {{:.2}} ms exceeds 25 ms limit", med);
        std::process::exit(1);
    }}
}}
"""
open(out, "w", encoding="utf8").write(code)
PY

rustc -O --edition 2021 -L /usr/lib -A warnings -o "$BIN" "$RUNNER"
"$BIN" "$WORDS" "$CORPUS"

# Also run all unit tests across src/autocorrect/*.rs
TEST_LIB="$TMP/ac_tests.rs"
TEST_BIN="$TMP/ac_tests"
python3 - "$SRC" "$TEST_LIB" <<'PY'
import os, sys
src, out = sys.argv[1:3]
mod_rs = open(os.path.join(src, "mod.rs"), encoding="utf8").read()
i = mod_rs.index("pub fn split_tail")
split_fn = mod_rs[i:mod_rs.index("\n}\n", i) + 3]
mods = "\n".join(
    f'#[path = "{os.path.join(src, f)}"] pub mod {f[:-3]};'
    for f in sorted(os.listdir(src))
    if f.endswith(".rs") and f not in ("mod.rs", "tapped.rs")
)
code = f"""#![allow(dead_code)]
mod sms_code {{ #[derive(Debug, Clone, PartialEq)] pub struct Code; impl Code {{ pub fn label(&self) -> String {{ String::new() }} }} }}
mod copied {{ #[derive(Debug, Clone, PartialEq)] pub struct Copied; impl Copied {{ pub fn label(&self) -> String {{ String::new() }} }} }}
mod autocorrect {{
{mods}
{split_fn}
}}
"""
open(out, "w", encoding="utf8").write(code)
PY
rustc --test -O --edition 2021 -L /usr/lib -A warnings -o "$TEST_BIN" "$TEST_LIB"
"$TEST_BIN"
