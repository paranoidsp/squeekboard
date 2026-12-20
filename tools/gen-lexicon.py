#!/usr/bin/env python3
"""Build the autocorrect word list (data/words/en.txt) for squeekboard-omamobile.

Input : a "word count" frequency list (hermitdave/FrequencyWords en_50k.txt,
        OpenSubtitles 2018, CC-BY-SA-4.0) and a hunspell en_US dictionary.
Output: "word count" lines, most frequent first. A word is kept only when
        hunspell accepts it; if hunspell accepts only the capitalised form
        (I, Monday, English) the capitalised form is written. Contractions,
        which the subtitle list splits ("don" "t"), are added from a table.

usage: gen-lexicon.py FREQ.txt DIC_BASE(without .dic/.aff) OUT [N=30000]
"""
import ctypes
import ctypes.util
import re
import sys

CONTRACTIONS = """
don't dont|don can't cant|can won't wont|won isn't isnt|isn aren't arent|aren
didn't didnt|didn doesn't doesnt|doesn wasn't wasnt|wasn weren't werent|weren
haven't havent|haven hasn't hasnt|hasn hadn't hadnt|hadn couldn't couldnt|couldn
wouldn't wouldnt|wouldn shouldn't shouldnt|shouldn mustn't mustnt|mustn
I'm im|i I've ive|i I'll ill|i I'd id|i
you're youre|you you've youve|you you'll youll|you you'd youd|you
he's hes|he she's shes|she it's its|it we're were|we we've weve|we we'll well|we
they're theyre|they they've theyve|they they'll theyll|they they'd theyd|they
that's thats|that there's theres|there what's whats|what let's lets|let
who's whos|who here's heres|here where's wheres|where how's hows|how
ain't aint|ain y'all yall|yall ma'am maam|ma
"""


def load_hunspell(base):
    lib = ctypes.CDLL(ctypes.util.find_library("hunspell-1.7") or "libhunspell-1.7.so.0")
    lib.Hunspell_create.restype = ctypes.c_void_p
    lib.Hunspell_create.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    lib.Hunspell_spell.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    h = lib.Hunspell_create((base + ".aff").encode(), (base + ".dic").encode())
    return lambda w: lib.Hunspell_spell(h, w.encode()) != 0


def main():
    freq_path, dic_base, out_path = sys.argv[1:4]
    n = int(sys.argv[4]) if len(sys.argv) > 4 else 30000
    spell = load_hunspell(dic_base)
    counts = {}
    order = []
    for line in open(freq_path, encoding="utf-8"):
        parts = line.split()
        if len(parts) != 2:
            continue
        w, c = parts[0], int(parts[1])
        if not re.fullmatch(r"[a-z]+", w):
            continue
        counts[w] = c
        order.append(w)
    out = []
    seen = set()
    for w in order:
        if len(out) >= n:
            break
        if len(w) == 1 and w not in ("a",):
            continue  # "i" -> handled as I below via capitalised check
        if spell(w):
            form = w
        elif spell(w.capitalize()):
            form = w.capitalize()
        else:
            continue
        if form.lower() in seen:
            continue
        seen.add(form.lower())
        out.append((form, counts[w]))
    out.append(("I", counts.get("i", 1)))
    seen.add("i")
    toks = CONTRACTIONS.split()
    for i in range(0, len(toks), 2):
        word, src = toks[i], toks[i + 1].split("|")
        if word.lower() in seen:
            continue
        # The subtitle list splits contractions ("don" "t"), so their counts
        # are lost. A first part that is no word of its own ("don", "didn")
        # carries the full count; a real word ("you", "can") is shared with
        # its plain uses, so take an eighth. Floored by the stripped form
        # ("dont": people typing without the apostrophe).
        first = counts.get(src[1], 0)
        if spell(src[1]) or src[1] == "i":
            first //= 8
        stripped = 0 if spell(src[0]) else counts.get(src[0], 0)
        c = max(stripped, first)
        out.append((word, max(c, 1)))
        seen.add(word.lower())
    out.sort(key=lambda t: -t[1])
    with open(out_path, "w", encoding="utf-8") as f:
        f.write("# squeekboard-omamobile autocorrect lexicon. Derived from hermitdave/FrequencyWords\n")
        f.write("# (OpenSubtitles 2018 en_50k, CC-BY-SA-4.0), filtered by hunspell en_US. tools/gen-lexicon.py\n")
        for w, c in out:
            f.write(f"{w} {c}\n")
    print(f"{len(out)} words -> {out_path}")


if __name__ == "__main__":
    main()
