"""Find statements that block while holding a lock guard taken in their own condition.

Under Rust 2021 a temporary created in an `if let` / `while let` condition lives until the
end of the whole statement, `else` blocks included; a `match` scrutinee's temporaries live
for the whole `match` in every edition. So in

    if let Some(c) = cache.read().unwrap().get(id) { .. } else { cache.write().unwrap() .. }
(std locks need .unwrap(); parking_lot locks, used since P1-17, do not: both forms match.)

the `else` block asks for the write lock while the same thread still holds the read guard,
and deadlocks (P1-34). Joining a thread or sleeping in such a statement blocks every other
user of the lock for as long as it takes (P1-02).

Findings:
  relock  the statement locks the same receiver again: always a deadlock (or a panic)
  join    the statement joins a thread while holding the guard
  sleep   the statement sleeps while holding the guard

Exit status is 1 when any relock is found, or any finding at all with --strict.
Limits: the lock call must be on the statement's first line, before its first `{`;
locks taken inside called functions are not followed.

usage: python scripts/guardsweep.py [--strict] [--verbose] [src dir, default src-tauri/src]
"""
import os
import re
import sys

LOCK_IN_CONDITION = re.compile(
    r"\b(if let|while let|match)\b.*?\b([A-Za-z_][\w.]*)\.(lock|read|write)\(\)(?:\.unwrap\(\))?"
)
CHAR_LITERAL = re.compile(r"'(\\.|[^\\'])'")
RAW_STRING = re.compile(r'r(#*)"')


def skip_non_code(text, i):
    """If a comment, string or char literal starts at i, return the index just past it."""
    if text.startswith("//", i):
        end = text.find("\n", i)
        return len(text) if end < 0 else end
    if text.startswith("/*", i):
        end = text.find("*/", i + 2)
        return len(text) if end < 0 else end + 2
    raw = RAW_STRING.match(text, i)
    if raw and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
        closing = '"' + raw.group(1)
        end = text.find(closing, raw.end())
        return len(text) if end < 0 else end + len(closing)
    if text[i] == '"':
        j = i + 1
        while j < len(text) and text[j] != '"':
            j += 2 if text[j] == "\\" else 1
        return j + 1
    if text[i] == "'":
        lit = CHAR_LITERAL.match(text, i)
        if lit:
            return lit.end()
    return None


def statement_end(text, start):
    """Index of the `}` that ends the statement starting at `start`, following `else` chains."""
    depth = 0
    opened = False
    i = start
    while i < len(text):
        skipped = skip_non_code(text, i)
        if skipped is not None:
            i = skipped
            continue
        c = text[i]
        if c == "{":
            depth += 1
            opened = True
        elif c == "}":
            depth -= 1
            if opened and depth == 0:
                j = i + 1
                while j < len(text) and text[j].isspace():
                    j += 1
                if text.startswith("else", j) and not (text[j + 4 : j + 5].isalnum() or text[j + 4 : j + 5] == "_"):
                    i = j + 4
                    continue
                return i
        i += 1
    return len(text) - 1


def line_of(text, index):
    return text.count("\n", 0, index) + 1


def sweep(root):
    results = []
    for dirpath, _, files in os.walk(root):
        for name in sorted(files):
            if not name.endswith(".rs"):
                continue
            path = os.path.join(dirpath, name)
            with open(path, encoding="utf-8") as fh:
                text = fh.read()
            offset = 0
            for line in text.split("\n"):
                code = line.split("//")[0]
                m = LOCK_IN_CONDITION.search(code)
                brace = code.find("{")
                if m and (brace < 0 or m.end() <= brace):
                    start = offset + m.start()
                    end = statement_end(text, start)
                    body = text[offset + m.end() : end + 1]
                    body_start = line_of(text, offset + m.end())
                    receiver = m.group(2)
                    relock = re.compile(re.escape(receiver) + r"\s*\.(lock|read|write)\(\)")
                    findings = []
                    for k, body_line in enumerate(body.split("\n")):
                        body_code = body_line.split("//")[0]
                        where = body_start + k
                        if relock.search(body_code):
                            findings.append(("relock", where))
                        if ".join()" in body_code:
                            findings.append(("join", where))
                        if "thread::sleep" in body_code:
                            findings.append(("sleep", where))
                    rel = os.path.relpath(path, root).replace("\\", "/")
                    results.append((rel, line_of(text, start), line_of(text, end), m.group(1), receiver, m.group(3), findings))
                offset += len(line) + 1
    return results


def main(argv):
    strict = "--strict" in argv
    verbose = "--verbose" in argv
    args = [a for a in argv if not a.startswith("--")]
    root = args[0] if args else os.path.join("src-tauri", "src")
    results = sweep(root)
    relocks = 0
    others = 0
    for rel, first, last, kind, receiver, method, findings in results:
        if not findings and not verbose:
            continue
        detail = ", ".join(f"{what} at line {where}" for what, where in findings) or "ok"
        print(f"{rel}:{first}-{last}  [{kind} on {receiver}.{method}()]  {detail}")
        relocks += sum(1 for what, _ in findings if what == "relock")
        others += sum(1 for what, _ in findings if what != "relock")
    print(f"{len(results)} statements take a lock in their condition: {relocks} relock, {others} join/sleep findings")
    failed = relocks > 0 or (strict and others > 0)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
