#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Writes the English keyboards for web addresses, e-mail addresses and terminals from data/keyboards/us.yaml and us_wide.yaml.

The keys are where they are everywhere else. Only the comma's place differs: "/" for a web address, "@" for an e-mail address
(held, both open the menu as the comma does; the comma is on ?123). A terminal has a row with Esc, Tab, Ctrl, Alt, : / { | and
two arrows on top (more signs by sliding from a key: ROW_CHOICES in src/submission.rs; left and right by sliding on the space bar), and
what the other keyboards have no room for behind shift. Run it after a change of us.yaml:
    tools/gen-fields.py          writes the files        tools/gen-fields.py --check      1 if one of them is old
"""
import os, re, sys
D = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "data/keyboards")
# The terminal's extra row, as shares of the width: 171, 115 and 97 px of 1080, and 109 px for an arrow
ESC, CTRL, KEY = .158, .1065, .09
HEAD = "# SPDX-License-Identifier: GPL-3.0-or-later\n# Made by tools/gen-fields.py from %s: change that one.\n---\n"
LOW = '- "show_numbers comma space-letters . Return-letters"'

def body(name): s = open(os.path.join(D, name)).read(); return s[s.index("---\n") + 4:].rstrip("\n") + "\n"

def address(s, key, sign):
    assert s.count(LOW) == 2
    return s.replace(LOW, LOW.replace("comma", key)) + '    # Held, it opens the menu of the settings, as the comma does\n    %s:\n        outline: "large"\n        text: "%s"\n' % (key, sign)

def terminal(s, wide):
    ratio, row, bar = (1.15, 26, 30) if wide else (404.1 / 356.57, 32, 36)
    head, rest = s.split("views:\n"); views, buttons = rest.split("buttons:\n")
    views = views.replace('"Esc-numbers ', '"Mic ')   # it has its Esc in the row above
    def scale(m):
        name, w, h = m[1], float(m[2]) * ratio, bar if m[1] in ("mic", "paste", "emoji", "hide") else m[3]
        return "    %-20s { width: %.3f, height: %s }" % (name + ":", w, h)
    head = re.sub(r"(?m)^    ([\w-]+):\s*\{ width: ([\d.]+),\s*height: (\d+) \}", scale, head).rstrip("\n") + "\n"
    full = 10 * float(re.search(r"default:\s*\{ width: ([\d.]+)", head)[1])
    size = lambda name, share, h: "    %-20s { width: %.3f, height: %s }\n" % (name + ":", full * share, h)
    key = 42 if wide else 52
    head += (size("term-esc", ESC, row) + size("term-ctrl", CTRL, row) + size("term-key", KEY, row) + size("term-arrow", (1 - ESC - CTRL - 6 * KEY) / 2, row) + size("small-row", (1 - ESC - CTRL - 2 * KEY) / 6, row) + size("action", 1 / 6, key) + size("halfwidth", 1 / 20, key))
    extra = '        - "Esc-small Tab-small Ctrl Alt :-small /-small {-small |-small ↑ ↓"\n'
    more = '        - "Esc-small Tab-small Ctrl Alt Shift show_actions PageUp PageDown Home End"\n'
    out = ""
    for part in re.split(r"(?m)^(?=    \w+:\n)", views.rstrip("\n") + "\n"):
        if not part: continue
        lines = part.splitlines(True); out += "".join(lines[:2]) + (more if lines[0].strip() == "upper:" else extra) + "".join(lines[2:])
    out = out.replace('"a s d f g h j k l"', '"quote-thin a s d f g h j k l --thin"').replace('"A S D F G H J K L"', '"/-thin A S D F G H J K L |-thin"')
    out += ('    actions:\n        - "Mic show_compact Paste Emoji Hide"\n' + more.replace("show_actions", "Ins-small") + '        - "F1 F2 F3 F4 F5 F6"\n        - "F7 F8 F9 F10 F11 F12"\n'
            '        - "Esc Tab Pause Insert Up Del"\n        - "show_letters_actions Menu Break Left Down Right"\n\n')
    def b(name, outline, **more):
        q = lambda v: '"%s"' % v.replace("\\", "\\\\").replace('"', '\\"')
        return "    %s:\n        outline: \"%s\"\n" % (q(name), outline) + "".join("        %s: %s\n" % (k, q(v)) for k, v in more.items())
    keys = "    # The terminal's own keys\n" + "".join(b("F%d" % i, "action", keysym="F%d" % i) for i in range(1, 13))
    keys += b("Esc", "action", keysym="Escape") + b("Esc-small", "term-esc", keysym="Escape", label="Esc") + b("Tab", "action", keysym="Tab") + b("Tab-small", "term-key", keysym="Tab", label="Tab")
    keys += b("Del", "action", keysym="Delete") + "".join(b(k, "action", keysym=k) for k in ("Insert", "Menu", "Pause", "Break"))
    keys += b("Ins-small", "small-row", keysym="Insert", label="Ins") + b("Home", "small-row", keysym="Home") + b("End", "small-row", keysym="End")
    keys += b("PageUp", "small-row", keysym="Page_Up", label="Pg↑") + b("PageDown", "small-row", keysym="Page_Down", label="Pg↓")
    for sign, sym in (("←", "Left"), ("↑", "Up"), ("↓", "Down"), ("→", "Right")): keys += (b(sign, "term-arrow", keysym=sym) if sign in "↑↓" else "") + b(sym, "action", keysym=sym, label=sign)
    keys += b("Ctrl", "term-ctrl", modifier="Control", label="Ctrl") + b("Alt", "term-key", modifier="Alt", label="Alt") + b("Shift", "small-row", modifier="Shift", label="Shift")
    keys += "".join(b(c + "-thin", "halfwidth", text=c) for c in "-/|") + b("quote-thin", "halfwidth", text='"') + "".join(b(c + "-small", "term-key", text=c) for c in ":/{|")
    view = '    %s:\n        action:\n            set_view: "%s"\n        outline: "%s"\n        label: "%s"\n'
    keys += view % ("show_actions", "actions", "small-row", ">_") + view % ("show_letters_actions", "base", "action", "ABC")
    return head + "\nviews:\n" + out + "buttons:\n" + buttons + keys

old = 0
for w in ("", "_wide"):
    s = body("us%s.yaml" % w)
    for field, text in (("url", address(s, "comma-slash", "/")), ("email", address(s, "comma-at", "@")), ("terminal", terminal(s, bool(w)))):
        f = os.path.join(D, field, "us%s.yaml" % w); text = HEAD % ("us%s.yaml" % w) + text
        if "--check" in sys.argv: old |= open(f).read() != text
        else: open(f, "w").write(text)
sys.exit(old)
