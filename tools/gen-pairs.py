#!/usr/bin/env python3
"""Word pairs for autocorrect and the next word: data/words/pairs.txt

  python3 -I tools/gen-pairs.py eng_sentences.tsv.bz2 data/words/en.txt > data/words/pairs.txt

Source: Tatoeba's English sentences, https://tatoeba.org, CC BY 2.0 FR
(https://downloads.tatoeba.org/exports/per_language/eng/eng_sentences.tsv.bz2).
One line for each first word: the word, how often it came, then the words
after it with their counts, most frequent first. "^" is the start of a
sentence. Only words of en.txt written in lower case, and "I": no names, no
places. No rude words. Every 50th sentence is left out, to measure with
(--held-out FILE writes those).
"""
import bz2, collections, re, sys

RUDE = re.compile(r"^(f+u+c+k|motherf|shit|bullsh|bitch|cunt|dick(s|head)?$|cock(s|sucker)?$|puss(y|ies)$|ass(es|hole|holes)?$|arse|bastard|whore|slut|nigg|fag|piss|wank|twat|tits?$|boobs?$|penis|vagina|rap(e|ed|es|ist|ists|ing)$|damn|crap|sex|porn|nude|naked|horny|kill|suicid|murder|jew|nazi|hitler|retard|dumb|stupid|idiot|fat$|ugly|hate|die$|dead$)")
MIN, MOST = 3, 150

def main(src, words, held_out=None):
    ok = set()
    # (in en.txt as a common noun; in these sentences he is the hero of every fifth)
    names = {"tom", "mary", "john"}
    for l in open(words, encoding="utf-8"):
        w = l.split()
        if l.startswith("#") or not w: continue
        if w[0] == w[0].lower() or w[0].startswith("I'") or w[0] == "I": ok.add(w[0].lower())
    ok -= names
    pairs, total = collections.defaultdict(collections.Counter), collections.Counter()
    out = open(held_out, "w", encoding="utf-8") if held_out else None
    for l in bz2.open(src, "rt", encoding="utf-8"):
        i, _, text = l.rstrip("\n").split("\t", 2)
        if int(i) % 50 == 7:
            if out: out.write(text + "\n")
            continue
        text = text.replace("\u2019", "'")
        for part in re.split(r"[.!?]+(?:\s+|$)", text):
            prev = "^"
            for t in re.findall(r"[^\W\d_]+(?:'[^\W\d_]+)*|\S", part):
                w = t.lower()
                if w in '"\'': continue
                if w not in ok: prev = None; continue
                if prev:
                    total[prev] += 1
                    pairs[prev][w] += 1
                prev = w
    print("# squeekboard-omamobile word pairs, counted by tools/gen-pairs.py from the")
    print("# English sentences of Tatoeba (https://tatoeba.org), CC BY 2.0 FR")
    for p in sorted(pairs):
        n = [(w, c) for w, c in pairs[p].most_common() if c >= MIN and not RUDE.match(w)][:MOST]
        if n: print(p, total[p], *(f"{w} {c}" for w, c in n))

if __name__ == "__main__":
    a = sys.argv[1:]; h = None
    if "--held-out" in a: k = a.index("--held-out"); h = a[k + 1]; del a[k:k + 2]
    main(a[0], a[1], h)
