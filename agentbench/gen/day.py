# SPDX-License-Identifier: (MIT OR Apache-2.0)
from common import write, cases
import random
R = random.Random(7)

# 1 fizzbuzz
def fizz(inp):
    n = int(inp.strip())
    out = []
    for i in range(1, n + 1):
        out.append("FizzBuzz" if i % 15 == 0 else "Fizz" if i % 3 == 0 else "Buzz" if i % 5 == 0 else str(i))
    return "\n".join(out)
write("day_fizzbuzz", "FizzBuzz", "day", ["loops", "conditionals"], """
The input is a single non-negative integer n. Output the FizzBuzz sequence for 1
through n inclusive, one entry per line:

- a multiple of 3 is `Fizz`
- a multiple of 5 is `Buzz`
- a multiple of both is `FizzBuzz`
- anything else is the number itself

When n is 0 the output is empty.
""", cases(fizz, ["5", "15", "0"]), cases(fizz, ["1", "3", "30", "100", "16"]))

# 2 digits
def digits(inp):
    out = []
    for line in inp.split("\n"):
        line = line.strip()
        if not line: continue
        n = int(line)
        s = str(abs(n))
        ds = sum(int(c) for c in s)
        rev = int(s[::-1]) * (-1 if n < 0 else 1)
        pal = "yes" if n >= 0 and s == s[::-1] else "no"
        out.append(f"{ds} {rev} {pal}")
    return "\n".join(out)
write("day_digits", "Digit arithmetic", "day", ["integers", "loops"], """
The input has one integer per line. For each, output one line with three
fields separated by single spaces:

1. the sum of its decimal digits; a negative number uses the digits of its
   magnitude, so -123 gives 6
2. its digits reversed, keeping the sign, with leading zeros dropped: -120 gives
   -21
3. `yes` if its digits read the same both ways, otherwise `no`. A negative number
   is never a palindrome.

Blank lines are skipped. Every number fits in a signed 64-bit integer, and so does
its reversal.
""", cases(digits, ["123\n-120\n121", "0", "7\n10\n-7"]),
    cases(digits, ["1001\n-1001", "9876543210", "100\n\n5", "-5\n-9", "12321\n1232",
                   "1000000000000000000", "-111111111111111111"]))

# 3 grades
def grades(inp):
    out = []; counts = {}
    for line in inp.split("\n"):
        line = line.strip()
        if not line: continue
        s = int(line)
        g = ("invalid" if s < 0 or s > 100 else "A" if s >= 90 else "B" if s >= 80 else
             "C" if s >= 70 else "D" if s >= 60 else "F")
        out.append(g)
        if g != "invalid": counts[g] = counts.get(g, 0) + 1
    out.append(" ".join(f"{k}={counts[k]}" for k in "ABCDF" if k in counts))
    return "\n".join(out)
write("day_grades", "Grades and a histogram", "day", ["conditionals", "maps"], """
The input has one integer exam score per line. Output one letter grade per
score, in order: `A` for 90 and up, `B` for 80-89, `C` for 70-79, `D` for 60-69,
`F` below 60. A score above 100 or below 0 is `invalid`.

After the grades, output one final line counting the letters, in the order
A B C D F, as `letter=count` separated by single spaces. Letters nobody got are
left out, and `invalid` is never counted. If no letter was given, the final line
is empty.

Blank lines are skipped.
""", cases(grades, ["95\n85\n72\n61\n40", "100\n90\n89", "101"]),
    cases(grades, ["0\n59\n60", "-1\n50", "70\n70\n70\n79", "", "88\n\n 92 \n100\n0",
                   "\n".join(str(R.randint(-5, 105)) for _ in range(40))]))

# 4 roman
def to_roman(n):
    vals = [(1000,"M"),(900,"CM"),(500,"D"),(400,"CD"),(100,"C"),(90,"XC"),(50,"L"),(40,"XL"),(10,"X"),(9,"IX"),(5,"V"),(4,"IV"),(1,"I")]
    out = ""
    for v, s in vals:
        while n >= v: out += s; n -= v
    return out
ROMAN = {to_roman(i): i for i in range(1, 4000)}
def roman(inp):
    out = []
    for line in inp.split("\n"):
        line = line.strip()
        if not line: continue
        if line.isdigit():
            n = int(line)
            out.append(to_roman(n) if 1 <= n <= 3999 else "error")
        else:
            out.append(str(ROMAN[line]) if line in ROMAN else "error")
    return "\n".join(out)
write("day_roman", "Roman numerals", "day", ["strings", "loops"], """
Convert between Roman numerals and integers, for 1 through 3999.

The input has one item per line. A line of decimal digits is a number: output
its Roman numeral. Any other line is a Roman numeral: output its value.

Use the standard subtractive forms (4 is `IV`, 9 is `IX`, 40 is `XL`, 900 is
`CM`), and accept only numerals written that way — the canonical spelling of a
value from 1 to 3999. A number outside 1..3999, or a line that isn't a canonical
numeral, outputs `error`.

Blank lines are skipped.
""", cases(roman, ["1994\nMCMXCIV", "4\nIX", "0"]),
    cases(roman, ["3999\nMMMCMXCIX", "IIII\nVX\nIC", "4000\nMMMM", "1\nI\n40\nXL\n900\nCM",
                  "abc\nXLII\n2024", "\n".join(str(R.randint(1, 3999)) for _ in range(20)),
                  "\n".join(to_roman(R.randint(1, 3999)) for _ in range(20)), "xiv\nMCMLXXXIV"]))

# 5 stats
def stats(inp):
    vals = [float(l) for l in inp.split("\n") if l.strip()]
    if not vals: return "no data"
    c = len(vals); t = sum(vals)
    return "\n".join([f"count {c}", f"sum {t:.2f}", f"min {min(vals):.2f}", f"max {max(vals):.2f}",
                      f"mean {t / c:.2f}", f"span {max(vals) - min(vals):.2f}"])
write("day_stats", "Summary statistics", "day", ["floats", "formatting"], """
The input has one decimal number per line, possibly negative. Blank lines are
skipped. Output six lines:

```
count <how many>
sum <total>
min <smallest>
max <largest>
mean <total / count>
span <largest - smallest>
```

Every value except the count is printed with exactly two digits after the
decimal point, rounded to nearest. If there are no numbers at all, output just
`no data`.
""", cases(stats, ["1\n2\n3\n4", "2.5", ""]),
    cases(stats, ["-1.5\n1.5", "10\n\n20\n30.25", "  \n", "0.1\n0.2\n0.3",
                  "\n".join(str(R.randint(-1000, 1000) / 8) for _ in range(30)), "-7\n-3\n-12"]))

# 6 temperature
def temp(inp):
    a, b, s = map(int, inp.split())
    out = []
    if s > 0 and b >= a:
        c = a
        while c <= b:
            out.append(f"{c} {c * 9 / 5 + 32:.1f}")
            c += s
    return "\n".join(out)
write("day_temperature", "Temperature table", "day", ["floats", "loops", "formatting"], """
The input is three integers separated by spaces: `start stop step`. Walk Celsius
from start up to and including stop, in increments of step, and output one line
per point: the Celsius value as an integer, a space, and the Fahrenheit reading
(F = C × 9/5 + 32) with exactly one digit after the decimal point.

A step of zero or less, or a stop below start, produces no output. The last
point is the largest one that doesn't pass stop.
""", cases(temp, ["0 100 25", "-40 -30 5", "10 0 1"]),
    cases(temp, ["0 0 1", "1 1 0", "-17 -17 3", "0 10 3", "5 10 -1", "-5 5 1", "36 38 1"]))

# 7 word frequency
def wf(inp):
    lines = inp.split("\n")
    k = int(lines[0].strip())
    words = " ".join(lines[1:]).lower().split()
    c = {}
    for w in words: c[w] = c.get(w, 0) + 1
    top = sorted(c.items(), key=lambda kv: (-kv[1], kv[0]))[:k]
    return "\n".join(f"{w} {n}" for w, n in top)
write("day_word_frequency", "Word frequencies", "day", ["strings", "maps", "sorting"], """
The first line of the input is an integer k. The rest is text. Split the text
on whitespace (spaces, tabs and newlines), lowercase every word, and count how
often each one appears. Punctuation is part of a word: `end.` and `end` are
different words.

Output the k most frequent words, one per line, as `word count`. Higher counts
come first; words with the same count are in alphabetical order. If there are
fewer than k distinct words, output all of them.
""", cases(wf, ["2\nthe cat and the hat", "3\nb a c b a", "5\n"]),
    cases(wf, ["1\nZeta zeta ALPHA alpha", "10\none\ttwo  two\nthree three three", "0\na a a",
               "2\nend. end end, END.", "4\n" + " ".join(R.choice(["red","green","blue","cyan","Red","GREEN"]) for _ in range(200)),
               "3\n   "]))

# 8 caesar
def caesar(inp):
    first, _, text = inp.partition("\n")
    k = int(first.strip()) % 26
    out = []
    for ch in text:
        if "a" <= ch <= "z": out.append(chr((ord(ch) - 97 + k) % 26 + 97))
        elif "A" <= ch <= "Z": out.append(chr((ord(ch) - 65 + k) % 26 + 65))
        else: out.append(ch)
    return "".join(out)
write("day_caesar", "Caesar cipher", "day", ["strings", "chars", "modular arithmetic"], """
The first line of the input is an integer shift, which may be negative or larger
than 26. Everything after that first newline is the text. Shift every ASCII
letter forward through the alphabet by the shift, wrapping around and keeping
its case; every other character, including newlines and non-ASCII letters, is
unchanged. Output the shifted text.
""", cases(caesar, ["3\nHello, World!", "-1\nabc xyz", "26\nSame"]),
    cases(caesar, ["13\nWhy did the chicken cross the road?\nTo get to the other side.", "0\n", "-27\nBcd",
                   "52\nzZ", "1\nzebra ZEBRA 123 ñ é", "100\nThe quick brown fox", "-100\nJumps over the lazy dog."]))

# 9 anagrams
def anag(inp):
    out = []
    for line in inp.split("\n"):
        if not line.strip(): continue
        a, b = line.split(",")
        norm = lambda s: sorted(c for c in s.lower() if c.isalpha())
        out.append("yes" if norm(a) == norm(b) else "no")
    return "\n".join(out)
write("day_anagrams", "Anagram pairs", "day", ["strings", "sorting"], """
Each non-blank line of the input holds two phrases separated by one comma. For
each line output `yes` if the phrases are anagrams of each other, otherwise
`no`.

Only the ASCII letters count, and case doesn't matter: spaces, digits and
punctuation are ignored. Two phrases with no letters at all are anagrams.
""", cases(anag, ["listen,silent\napple,paple\nabc,abd", "Dormitory,Dirty room", "a,aa"]),
    cases(anag, ["The eyes,They see", "Astronomer,Moon starer!\nhello,world", "123,456", "ab,b a\nab,abb",
                 "Conversation,Voices rant on\n\nSchoolmaster,The classroom", "aabb,abab\nabc,cbaa"]))

# 10 vowels
def vow(inp):
    out = []
    for line in inp.split("\n"):
        v = sum(1 for c in line.lower() if c in "aeiou")
        cons = sum(1 for c in line.lower() if "a" <= c <= "z" and c not in "aeiou")
        out.append(f"{v} {cons}")
    return "\n".join(out)
write("day_vowels", "Count vowels and consonants", "day", ["strings", "chars"], """
For every line of the input, including blank ones, output one line with two
numbers separated by a space: how many vowels the line has, and how many
consonants.

Vowels are a, e, i, o, u in either case. Consonants are the other ASCII letters.
Nothing else counts as either — not digits, not spaces, not `y`-as-a-vowel, not
accented letters.
""", cases(vow, ["Hello World", "AEIOU xyz\n\n123", "rhythm"]),
    cases(vow, ["", "a", "The Quick Brown Fox Jumps Over The Lazy Dog", "café naïve", "  \n\t\nb",
                "\n".join("".join(R.choice("abcdeFGHIou 12!") for _ in range(30)) for _ in range(10))]))

# 11 leap years
def leap(inp):
    out = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        y = int(l)
        out.append("leap" if (y % 4 == 0 and y % 100 != 0) or y % 400 == 0 else "common")
    return "\n".join(out)
write("day_leap_years", "Leap years", "day", ["integers", "conditionals"], """
The input has one year per line (a positive integer in the Gregorian calendar).
For each, output `leap` or `common`.

A year is a leap year when it is divisible by 4, except that a year divisible
by 100 is not, except that a year divisible by 400 is. Blank lines are skipped.
""", cases(leap, ["2024\n2023", "1900", "2000"]),
    cases(leap, ["4\n1\n100\n400", "1600\n1700\n1800", "2100\n2400", "\n1996\n\n", "\n".join(str(R.randint(1, 3000)) for _ in range(25))]))

# 12 binary / hex
def bases(inp):
    out = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        n = int(l)
        sign = "-" if n < 0 else ""
        out.append(f"{sign}{bin(abs(n))[2:]} {sign}{hex(abs(n))[2:]}")
    return "\n".join(out)
write("day_binary", "Binary and hex", "day", ["integers", "strings"], """
The input has one integer per line. For each, output its binary and its
lowercase hexadecimal form, separated by a space, with no prefix and no leading
zeros. Zero is `0 0`. A negative number is its magnitude with a leading `-` in
both forms: -10 is `-1010 -a`.

Every number fits in a signed 64-bit integer but may be as small as -2^63 + 1.
Blank lines are skipped.
""", cases(bases, ["10\n255", "0", "-10"]),
    cases(bases, ["1\n2\n16", "9223372036854775807", "-9223372036854775807", "4096\n4095", "\n".join(str(R.randint(-10**12, 10**12)) for _ in range(15))]))

# 13 triangle
def tri(inp):
    out = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        a, b, c = sorted(map(int, l.split()))
        if a <= 0 or a + b <= c: out.append("invalid")
        elif a == c: out.append("equilateral")
        elif a == b or b == c: out.append("isosceles")
        else: out.append("scalene")
    return "\n".join(out)
write("day_triangle", "Classify triangles", "day", ["integers", "conditionals"], """
Each non-blank line of the input holds three integer side lengths separated by
spaces. Output one word per line: `equilateral` (all three equal), `isosceles`
(exactly two equal), `scalene` (all different), or `invalid`.

A triangle is invalid when any side is zero or negative, or when the two
shorter sides together are not strictly longer than the longest — so `1 2 3` is
invalid.
""", cases(tri, ["3 3 3\n3 4 5\n2 2 3", "1 2 3", "0 0 0"]),
    cases(tri, ["5 5 8\n8 5 5\n5 8 5", "-1 2 2", "1 1 2\n1 1 1", "10 1 1", "7 10 5\n2 3 4",
                "1000000000 1000000000 1000000000", "\n".join(" ".join(str(R.randint(-1, 9)) for _ in range(3)) for _ in range(20))]))

# 14 run length
def rle_enc(s):
    out = []; i = 0
    while i < len(s):
        j = i
        while j < len(s) and s[j] == s[i]: j += 1
        out.append(f"{j - i}{s[i]}"); i = j
    return "".join(out)
def rle_dec(s):
    out = []; num = ""
    for ch in s:
        if ch.isdigit(): num += ch
        else: out.append(ch * int(num)); num = ""
    return "".join(out)
def rle(inp):
    out = []
    for l in inp.split("\n"):
        if not l: continue
        cmd, _, arg = l.partition(" ")
        out.append(rle_enc(arg) if cmd == "encode" else rle_dec(arg))
    return "\n".join(out)
write("day_run_length", "Run-length encoding", "day", ["strings", "loops"], """
Each non-empty line of the input is a command: `encode <text>` or
`decode <text>`, with exactly one space after the command word. The text runs
to the end of the line and may contain spaces, but never digits.

`encode` replaces every run of the same character with the run's length
followed by the character, so `aaabcc` becomes `3a1b2c`. The length is always
written, even when it is 1. `decode` reverses that; a length can have more than
one digit (`12x`). Output one line per command. Encoding an empty text gives an
empty line.
""", cases(rle, ["encode aaabcc\ndecode 3a1b2c", "encode a  b", "decode 12x1y"]),
    cases(rle, ["encode abc", "decode 1a1b1c", "encode zzzzzzzzzzzzzzz", "decode 100q",
                "encode   \ndecode 3 ", "encode xxYYxx", "decode 2.3!1?"]))

# 15 change
def change(inp):
    lines = [l for l in inp.split("\n") if l.strip()]
    coins = list(map(int, lines[0].split()))
    out = []
    for l in lines[1:]:
        amt = int(l)
        INF = 10**9
        best = [0] + [INF] * amt
        for a in range(1, amt + 1):
            for c in coins:
                if c <= a and best[a - c] + 1 < best[a]: best[a] = best[a - c] + 1
        out.append(str(best[amt]) if best[amt] < INF else "impossible")
    return "\n".join(out)
write("day_change", "Fewest coins", "day", ["dynamic programming", "arrays"], """
The first line of the input lists coin denominations, positive integers
separated by spaces. Every following non-blank line is an amount, a
non-negative integer up to 10000. For each amount output the smallest number of
coins that add up to it exactly, using any number of each denomination, or
`impossible` if no combination does. An amount of 0 takes 0 coins.

The denominations are not necessarily ones where taking the biggest coin first
works: with coins `1 3 4`, the amount 6 takes 2 coins (3 + 3), not 3.
""", cases(change, ["1 5 10 25\n63\n0", "1 3 4\n6", "2\n3"]),
    cases(change, ["5 7\n1\n12\n24", "1\n10000", "3 7 11\n9999\n1\n2", "25 10 1\n30", "4 9\n0\n17\n35", "186 419 83 408\n6249"]))

# 16 collatz
def collatz(inp):
    out = []
    for l in inp.split("\n"):
        if not l.strip(): continue
        n = int(l); steps = 0; peak = n
        while n != 1:
            n = n // 2 if n % 2 == 0 else 3 * n + 1
            steps += 1; peak = max(peak, n)
        out.append(f"{steps} {peak}")
    return "\n".join(out)
write("day_collatz", "Collatz sequences", "day", ["integers", "loops"], """
The input has one positive integer per line. For each one, repeatedly apply the
Collatz step — halve an even number, replace an odd one with 3n + 1 — until it
reaches 1. Output two numbers per line, separated by a space: how many steps
that took, and the largest value seen along the way (including the start).

1 takes 0 steps and peaks at 1. Blank lines are skipped. The peaks fit in a
signed 64-bit integer.
""", cases(collatz, ["6", "1\n2", "27"]),
    cases(collatz, ["7\n9", "97", "871", "77031", "837799", "\n".join(str(R.randint(1, 100000)) for _ in range(20)), "63728127"]))
