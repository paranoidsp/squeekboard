#!/usr/bin/env python3
"""Word pairs for autocorrect and the next word: data/words/pairs.txt

  python3 -I tools/gen-pairs.py eng_sentences.tsv.bz2 data/words/en.txt [--triples data/words/triples.txt] > data/words/pairs.txt

Source: Tatoeba's English sentences, https://tatoeba.org, CC BY 2.0 FR
(https://downloads.tatoeba.org/exports/per_language/eng/eng_sentences.tsv.bz2).
One line for each first word: the word, how often it came, then the words
after it with their counts, most frequent first. "^" is the start of a
sentence. Only words of en.txt written in lower case, and "I": no names, no
places. No rude words, and none that hurts when it is offered unasked. Every 50th sentence is left out, to measure with
(--held-out FILE writes those).

Triples: the same after two words, "in_the 90 ...", only where the two came 20 times or
more, and the 5 most frequent that came 10 times or more: for the next word.
"""
import bz2, collections, re, sys

RUDE = re.compile(r"^(f+u+c+k|motherf|shit|bullsh|bitch|cunt|dick(s|head)?$|cock(s|sucker)?$|puss(y|ies)$|ass(es|hole|holes)?$|arse|bastard|whore|slut|nigg|fag|piss|wank|twat|tits?$|boobs?$|penis|vagina|rap(e|ed|es|ist|ists|ing)$|damn|crap|sex|porn|nude|naked|horny|kill|suicid|murder|jew|nazi|hitler|retard|dumb|stupid|idiot|fat$|ugly|hate|die$|dead$)")
# as whole words: sexual, insulting, or a group of people: fine to type, not to be offered unasked
UNASKED = set("""breast breasts bosom bra panties condom condoms intercourse adultery stripper strippers prostitute prostitutes prostitution
molested molester virgin virgins butt butts
bum bums coward cowards fool fools foolish liar liars loser losers jerk jerks nerd nerds freak freaks psychopath dwarf dwarfs brat brats crazy insane
gay gays lesbian lesbians homosexual homosexuals catholic catholics christian christians protestant protestants muslim muslims hindu hindus whites blacks
foreigner foreigners immigrant immigrants refugee refugees disabled handicapped slave slaves slavery""".split())
MIN, MOST = 3, 150

def unasked(w): return bool(RUDE.match(w)) or w in UNASKED

def main(src, words, held_out=None, triples=None):
    ok = set()
    # (in en.txt as a common noun; in these sentences he is the hero of every fifth)
    names = {"tom", "mary", "john"}
    for l in open(words, encoding="utf-8"):
        w = l.split()
        if l.startswith("#") or not w: continue
        if w[0] == w[0].lower() or w[0].startswith("I'") or w[0] == "I": ok.add(w[0].lower())
    ok -= names
    pairs, total = collections.defaultdict(collections.Counter), collections.Counter()
    after2, total2 = collections.defaultdict(collections.Counter), collections.Counter()
    out = open(held_out, "w", encoding="utf-8") if held_out else None
    for l in bz2.open(src, "rt", encoding="utf-8"):
        i, _, text = l.rstrip("\n").split("\t", 2)
        if int(i) % 50 == 7:
            if out: out.write(text + "\n")
            continue
        text = text.replace("\u2019", "'")
        for part in re.split(r"[.!?]+(?:\s+|$)", text):
            prev, two = "^", None
            for t in re.findall(r"[^\W\d_]+(?:'[^\W\d_]+)*|\S", part):
                w = t.lower()
                if w in '"\'': continue
                if w not in ok: prev = two = None; continue
                if prev:
                    total[prev] += 1
                    pairs[prev][w] += 1
                if two:
                    total2[two, prev] += 1
                    after2[two, prev][w] += 1
                prev, two = w, prev
    if triples:
        with open(triples, "w", encoding="utf-8") as f:
            f.write("# squeekboard-omamobile, the word after two words, counted by tools/gen-pairs.py from the\n")
            f.write("# English sentences of Tatoeba (https://tatoeba.org), CC BY 2.0 FR\n")
            for a, b in sorted(after2):
                n = [(w, c) for w, c in after2[a, b].most_common() if c >= 10 and not unasked(w)][:5]
                if n and total2[a, b] >= 20: print(a + "_" + b, total2[a, b], *(f"{w} {c}" for w, c in n), file=f)
    print("# squeekboard-omamobile word pairs, counted by tools/gen-pairs.py from the")
    print("# English sentences of Tatoeba (https://tatoeba.org), CC BY 2.0 FR")
    for p in sorted(pairs):
        n = [(w, c) for w, c in pairs[p].most_common() if c >= MIN and not unasked(w)][:MOST]
        if n: print(p, total[p], *(f"{w} {c}" for w, c in n))

if __name__ == "__main__":
    a = sys.argv[1:]; h = t = None
    if "--triples" in a: k = a.index("--triples"); t = a[k + 1]; del a[k:k + 2]
    if "--held-out" in a: k = a.index("--held-out"); h = a[k + 1]; del a[k:k + 2]
    main(a[0], a[1], h, t)
