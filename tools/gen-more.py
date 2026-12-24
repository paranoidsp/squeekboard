#!/usr/bin/env python3
"""Rarer words for autocorrect: data/words/more.txt, after data/words/en.txt

  python3 -I tools/gen-more.py en_full.txt HUNSPELL_BASE data/words/en.txt > data/words/more.txt

Source: hermitdave/FrequencyWords, content/2018/en/en_full.txt (OpenSubtitles 2018,
CC-BY-SA-4.0), words seen MIN times or more that hunspell en_US accepts in lower
case. One line for each count, most frequent first: the count, then its words.
Not in en.txt because swiping reads that one: more words would cost it time."""
import ctypes, re, sys
MIN = 12
def main(full, base, en):
    lib = ctypes.CDLL("libhunspell-1.7.so.0"); lib.Hunspell_create.restype = ctypes.c_void_p
    lib.Hunspell_create.argtypes = [ctypes.c_char_p] * 2; lib.Hunspell_spell.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    h = lib.Hunspell_create((base + ".aff").encode(), (base + ".dic").encode())
    have = {l.split()[0].lower() for l in open(en, encoding="utf8") if l[0] != "#" and l.strip()}
    by = {}
    for l in open(full, encoding="utf8"):
        w, c = l.rsplit(" ", 1); c = int(c)
        if c < MIN: break
        if w in have or not re.fullmatch("[a-z]{3,24}", w) or not lib.Hunspell_spell(h, w.encode()): continue
        by.setdefault(c, []).append(w)
    print("# squeekboard-omamobile, rarer words. Derived from hermitdave/FrequencyWords")
    print("# (OpenSubtitles 2018 en_full, CC-BY-SA-4.0), filtered by hunspell en_US. tools/gen-more.py")
    for c in sorted(by, reverse=True): print(c, *by[c])
main(*sys.argv[1:])
