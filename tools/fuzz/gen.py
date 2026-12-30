# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Random generator of valid Rask programs (Csmith-style).

Every program it writes is meant to type-check, terminate and have exactly one
right answer: integers stay small enough that no operation can overflow,
divisors are never zero, indexes are always in range, and nothing depends on
map order. The program folds every value it computes into a running checksum
`h` and prints it as it goes, so a wrong value anywhere shows as a different
line, and the first differing line says roughly where.

Same seed, same program: `python3 tools/fuzz/gen.py SEED`.
"""

import random
import re
import sys

BOUND = 100003  # every integer expression is reduced below this after each op
MOD = 1000000007


class T:
    """A type. kind: int, bool, str, struct, enum, vec, opt."""

    def __init__(self, kind, name=None, elem=None):
        self.kind = kind
        self.name = name
        self.elem = elem

    def __eq__(self, o):
        return isinstance(o, T) and (self.kind, self.name, self.elem) == (o.kind, o.name, o.elem)

    def __hash__(self):
        return hash((self.kind, self.name, self.elem))

    def rask(self):
        if self.kind == "int":
            return "i64"
        if self.kind == "bool":
            return "bool"
        if self.kind == "str":
            return "string"
        if self.kind == "vec":
            return f"Vec<{self.elem.rask()}>"
        if self.kind == "opt":
            return f"{self.elem.rask()}?"
        return self.name


INT = T("int")
BOOL = T("bool")
STR = T("str")


class StructDef:
    def __init__(self, name, fields, copies):
        self.name = name
        self.fields = fields  # list of (name, T)
        self.copies = copies


class EnumDef:
    def __init__(self, name, variants):
        self.name = name
        self.variants = variants  # list of (name, [(field, T)])

    @property
    def copies(self):
        return all(not fs for _, fs in self.variants)


class FuncDef:
    def __init__(self, name, params, ret, fallible=False, optional=False):
        self.name = name
        self.params = params  # list of (name, T, mode) mode in borrow/mutate/take
        self.ret = ret  # T or None
        self.fallible = fallible  # returns `ret or FErr`
        self.optional = optional  # returns `ret?`


class Var:
    def __init__(self, name, ty, mutable, depth):
        self.name = name
        self.ty = ty
        self.mutable = mutable
        self.alive = True
        self.depth = depth  # block depth it was declared at
        self.borrowed = False  # a `with` or `for` currently holds it


class Gen:
    def __init__(self, seed, size=1.0):
        self.rng = random.Random(seed)
        self.seed = seed
        self.size = size
        self.structs = []
        self.enums = []
        self.funcs = []
        self.counter = 0
        self.out = []

    # ---------- helpers ----------
    def r(self, p):
        return self.rng.random() < p

    def pick(self, xs):
        return self.rng.choice(xs)

    def fresh(self, prefix="v"):
        self.counter += 1
        return f"{prefix}{self.counter}"

    def is_copy(self, t):
        if t.kind in ("int", "bool", "str"):
            return True
        if t.kind == "struct":
            return self.struct(t.name).copies
        if t.kind == "enum":
            return self.enum(t.name).copies
        if t.kind == "opt":
            return self.is_copy(t.elem)
        return False

    def struct(self, name):
        return next(s for s in self.structs if s.name == name)

    def enum(self, name):
        return next(e for e in self.enums if e.name == name)

    def bnd(self, e):
        return f"({e}) % {BOUND}"

    # ---------- type declarations ----------
    def gen_types(self):
        nstruct = self.rng.randint(1, 4)
        for i in range(nstruct):
            name = f"S{i}"
            copies = self.r(0.4)
            fields = []
            for j in range(self.rng.randint(1, 4)):
                fty = self.field_type(copies)
                fields.append((f"f{j}", fty))
            if copies:
                # @copies: plain data, 16 bytes at most -> at most two i64/bool
                fields = [(n, t) for n, t in fields if t.kind in ("int", "bool")][:2]
                if not fields:
                    fields = [("f0", INT)]
            self.structs.append(StructDef(name, fields, copies))
        nenum = self.rng.randint(1, 3)
        for i in range(nenum):
            name = f"E{i}"
            variants = []
            payload_free = self.r(0.3)
            for j in range(self.rng.randint(2, 4)):
                fs = []
                if not payload_free:
                    for k in range(self.rng.randint(0, 2)):
                        opts = [INT, INT, BOOL, STR, T("vec", elem=INT)]
                        opts += [T("struct", s.name) for s in self.structs]
                        fs.append((f"q{k}", self.pick(opts)))
                variants.append((f"V{j}", fs))
            self.enums.append(EnumDef(name, variants))

    def field_type(self, copies):
        opts = [INT, INT, INT, BOOL, STR]
        if not copies:
            opts.append(T("vec", elem=INT))
            if self.structs:
                opts.append(T("struct", self.pick(self.structs).name))
        return self.pick(opts)

    def emit_types(self):
        lines = []
        for s in self.structs:
            if s.copies:
                lines.append("@copies")
            fs = ", ".join(f"{n}: {t.rask()}" for n, t in s.fields)
            lines.append(f"struct {s.name} {{ {fs} }}")
            lines.append("")
        for e in self.enums:
            lines.append(f"enum {e.name} {{")
            for vn, fs in e.variants:
                if fs:
                    lines.append(f"    {vn}(" + ", ".join(f"{n}: {t.rask()}" for n, t in fs) + ")")
                else:
                    lines.append(f"    {vn}")
            lines.append("}")
            lines.append("")
        lines.append("enum FErr {")
        lines.append("    Small(code: i64)")
        lines.append("    Odd")
        lines.append("}")
        lines.append("")
        return lines

    # ---------- hashing (value -> bounded i64) ----------
    def hash_fn_name(self, t):
        return f"hash_{t.name}"

    def emit_hash_fns(self):
        lines = []
        for s in self.structs:
            lines.append(f"func hash_{s.name}(x: {s.name}) -> i64 {{")
            lines.append("    mut a: i64 = 7")
            for n, t in s.fields:
                lines.append(f"    a = mix(a, {self.hash_expr(t, f'x.{n}')})")
            lines.append("    return a")
            lines.append("}")
            lines.append("")
        for e in self.enums:
            lines.append(f"func hash_{e.name}(x: {e.name}) -> i64 {{")
            lines.append("    return match x {")
            for i, (vn, fs) in enumerate(e.variants):
                if fs:
                    binds = ", ".join(n for n, _ in fs)
                    body = f"{i + 1}"
                    for n, t in fs:
                        body = f"mix({body}, {self.hash_expr(t, n)})"
                    lines.append(f"        {e.name}.{vn}({binds}) => {body},")
                else:
                    lines.append(f"        {e.name}.{vn} => {i + 1},")
            lines.append("    }")
            lines.append("}")
            lines.append("")
        for s in self.structs:
            lines += [
                f"func hash_vec_{s.name}(v: Vec<{s.name}>) -> i64 {{",
                "    mut a: i64 = 4",
                "    for x in v {",
                f"        a = mix(a, hash_{s.name}(x))",
                "    }",
                "    return mix(a, len_i(v.len()))",
                "}",
                "",
            ]
        lines += self.emit_methods()
        lines += [
            "func hash_vec(v: Vec<i64>) -> i64 {",
            "    mut a: i64 = 3",
            "    for x in v {",
            "        a = mix(a, x)",
            "    }",
            "    return mix(a, len_i(v.len()))",
            "}",
            "",
            "func hash_str(s: string) -> i64 {",
            "    mut a: i64 = 5",
            "    for c in s.chars() {",
            "        a = mix(a, c as i64)",
            "    }",
            "    return a",
            "}",
            "",
        ]
        return lines

    def emit_methods(self):
        """`val(self)` reads through the receiver, `bump(mutate self, d)` writes
        through it, so both receiver modes cross a call."""
        lines = []
        for s in self.structs:
            lines.append(f"extend {s.name} {{")
            lines.append("    func val(self) -> i64 {")
            lines.append(f"        return mix(hash_{s.name}(self), 3)")
            lines.append("    }")
            lines.append("")
            lines.append("    func bump(mutate self, d: i64) {")
            for n, t in s.fields:
                if t == INT:
                    lines.append(f"        self.{n} = (self.{n} + d) % {BOUND}")
                elif t == BOOL:
                    lines.append(f"        self.{n} = !self.{n}")
                elif t == STR:
                    lines.append(f'        self.{n} = "{{self.{n}}}{{d % 10}}"')
                elif t.kind == "vec":
                    lines.append(f"        self.{n}.push(d)")
                elif t.kind == "struct":
                    lines.append(f"        self.{n}.bump(d + 1)")
            lines.append("    }")
            lines.append("}")
            lines.append("")
        return lines

    def emit_valued(self):
        lines = []
        for s in self.structs:
            lines += [f"{s.name} implements Valued {{",
                      f"    func score(self) -> i64 {{ return mix(self.val(), {self.rng.randint(1, 99)}) }}",
                      "}", ""]
        return lines

    def hash_expr(self, t, e):
        if t.kind == "int":
            return e
        if t.kind == "bool":
            return f"(if {e} {{ 1 }} else {{ 2 }})"
        if t.kind == "str":
            return f"hash_str({e})"
        if t.kind == "vec":
            if t.elem == INT:
                return f"hash_vec({e})"
            return f"hash_vec_{t.elem.name}({e})"
        if t.kind == "opt":
            # optionals are hashed only through ?? on int
            return f"({e} ?? 11)"
        return f"hash_{t.name}({e})"

    # ---------- expressions ----------
    def vars_of(self, scope, t, need_alive=True):
        return [v for v in scope if v.ty == t and (v.alive or not need_alive)]

    def int_atom(self, scope):
        choices = []
        vs = self.vars_of(scope, INT)
        if vs:
            choices += [lambda: self.pick(vs).name] * 3
        # fields of struct vars
        fs = []
        for v in scope:
            if v.alive and v.ty.kind == "struct":
                for n, ft in self.struct(v.ty.name).fields:
                    if ft == INT:
                        fs.append(f"{v.name}.{n}")
        if fs:
            choices += [lambda: self.pick(fs)] * 2
        vecs = self.vars_of(scope, T("vec", elem=INT))
        if vecs:
            choices.append(lambda: f"len_i({self.pick(vecs).name}.len())")
        choices.append(lambda: str(self.rng.randint(-50, 300)))
        return self.pick(choices)()

    def expr(self, t, scope, depth):
        if t.kind == "int":
            return self.int_expr(scope, depth)
        if t.kind == "bool":
            return self.bool_expr(scope, depth)
        if t.kind == "str":
            return self.str_expr(scope, depth)
        if t.kind == "struct":
            return self.struct_expr(t, scope, depth)
        if t.kind == "enum":
            return self.enum_expr(t, scope, depth)
        if t.kind == "vec":
            return self.vec_expr(t, scope, depth)
        raise ValueError(t.kind)

    def int_expr(self, scope, depth):
        if depth <= 0 or self.r(0.25):
            return self.int_atom(scope)
        d = depth - 1
        k = self.rng.randint(0, 21)
        if k >= 16:
            return self.int_expr_more(k, scope, d)
        if k == 14:
            svs = [v for v in scope if v.alive and v.ty.kind == "struct"]
            if svs:
                return f"{self.pick(svs).name}.val()"
            return self.int_atom(scope)
        if k == 15:
            vecs = self.vars_of(scope, T("vec", elem=INT))
            if vecs:
                return self.seq_terminal(self.pick(vecs).name, scope, d)
            return self.int_atom(scope)
        if k <= 3:
            op = self.pick(["+", "-", "*", "+", "-"])
            return self.bnd(f"{self.int_expr(scope, d)} {op} {self.int_expr(scope, d)}")
        if k == 4:
            op = self.pick(["/", "%"])
            return f"({self.int_expr(scope, d)} {op} ({self.int_expr(scope, d)} % 7 + 8))"
        if k == 5:
            return f"(if {self.bool_expr(scope, d)} {{ {self.int_expr(scope, d)} }} else {{ {self.int_expr(scope, d)} }})"
        if k == 6:
            f = self.callable(INT, scope)
            if f:
                return f
            return self.int_atom(scope)
        if k == 7:
            # hash of something else in scope
            others = [v for v in scope if v.alive and v.ty.kind in ("struct", "enum", "vec", "str")]
            if others:
                v = self.pick(others)
                return self.hash_expr(v.ty, v.name)
            return self.int_atom(scope)
        if k == 8 and self.enums:
            e = self.pick(self.enums)
            evs = self.vars_of(scope, T("enum", e.name))
            scr = self.pick(evs).name if evs and self.r(0.7) else self.enum_expr(T("enum", e.name), scope, d)
            return self.match_int(e, scr, scope, d)
        if k == 9:
            # optional helper
            return f"(opt_pos({self.int_expr(scope, d)}) ?? {self.int_atom(scope)})"
        if k == 10:
            return f"(checked({self.int_expr(scope, d)}) catch _ => {self.int_atom(scope)})"
        if k == 11:
            vecs = self.vars_of(scope, T("vec", elem=INT))
            if vecs:
                v = self.pick(vecs).name
                return f"({v}.get(idx({self.int_expr(scope, d)}, {v}.len())) ?? 0)"
            return self.int_atom(scope)
        if k == 12:
            return f"{self.int_expr(scope, d)}.abs()"
        return self.int_atom(scope)

    def int_expr_more(self, k, scope, d):
        """Bits, floats, narrowing, strings, recursion, overflow."""
        a = f"({self.int_expr(scope, d)})"
        if k == 16:
            op = self.pick(["&", "|", "^"])
            return f"({a} {op} ({self.int_expr(scope, d)}))"
        if k == 17:
            if self.r(0.5):
                return f"({a} >> ((({self.int_atom(scope)}) % 8 + 8) % 8))"
            return self.bnd(f"({a} << ((({self.int_atom(scope)}) % 8 + 8) % 8))")
        if k == 18:
            fop = self.pick(["*", "/", "+", "-"])
            lit = self.pick(["1.5", "0.25", "3.0", "7.75"])
            conv = self.pick(["floor", "ceil", "round"])
            return f"({a}.to<f64>()! {fop} {lit}).{conv}<i64>()!"
        if k == 19:
            to = self.pick(["u8", "i8", "u16", "i16", "i32"])
            return f"({a}.{self.pick(['wrap', 'clamp'])}<{to}>() as i64)"
        if k == 20:
            ss = self.vars_of(scope, STR)
            s = self.pick(ss).name if ss else self.str_expr(scope, d)
            j = self.rng.randint(0, 4)
            if j == 0:
                return f"len_i({s}.trim().len())"
            if j == 1:
                return f"len_i({s}.split(\"{self.pick(['a', 'b', 'x'])}\").to_strings().len())"
            if j == 2:
                return f"len_i({s}.chars().count())"
            ivs = self.vars_of(scope, INT)
            if j == 3 and ivs:
                return f"(\"{{{self.pick(ivs).name}}}\".parse<i64>() catch _ => 0)"
            if j == 3:
                return f"({s}.parse<i64>() catch _ => 0)"
            return f"len_i({s}.replace(\"{self.pick(['a', 'b'])}\", \"{self.pick(['', 'zz', 'q'])}\").len())"
        ints = self.vars_of(scope, INT)
        if ints and self.r(0.1):
            # Overflows for |a + v| above about 10000: both backends must panic
            # alike. The variable keeps the checker from folding it (E0430).
            return f"(({a} + {self.pick(ints).name}) * 922337203685477)"
        return f"rec_f({a} % 20)"

    def seq_terminal(self, v, scope, depth):
        """A lazy chain over a Vec<i64>, closures capturing what's in scope."""
        x = self.fresh("x")
        inner = scope + [Var(x, INT, False, 99)]
        chain = v
        for _ in range(self.rng.randint(0, 2)):
            if self.r(0.5):
                chain += f".map(|{x}| {self.bnd(self.int_expr(inner, 1))})"
            else:
                chain += f".filter(|{x}| {self.bool_expr(inner, 1)})"
        k = self.rng.randint(0, 3)
        if k == 0:
            return self.bnd(f"{chain}.sum()")
        if k == 1:
            a = self.fresh("acc")
            acc = inner + [Var(a, INT, False, 99)]
            return f"{chain}.fold(0, |{a}, {x}| {self.bnd(self.int_expr(acc, 1))})"
        if k == 2:
            return f"len_i({chain}.count())"
        return f"(if {chain}.any(|{x}| {self.bool_expr(inner, 1)}) {{ 1 }} else {{ 0 }})"

    def match_int(self, e, scr, scope, depth):
        arms = []
        for vn, fs in e.variants:
            if fs:
                bs = [(self.fresh("b"), t) for _, t in fs]
                binds = ", ".join(f"{fn} as {n}" for (fn, _), (n, _) in zip(fs, bs))
                inner = scope + [Var(n, t, False, 99) for n, t in bs]
                arms.append(f"{e.name}.{vn}({binds}) => {self.int_expr(inner, depth)}")
            else:
                arms.append(f"{e.name}.{vn} => {self.int_expr(scope, depth)}")
        if self.r(0.2) and len(arms) > 1:
            arms = arms[:-1] + [f"_ => {self.int_expr(scope, depth)}"]
        return f"(match {scr} {{ " + ", ".join(arms) + " })"

    def bool_expr(self, scope, depth):
        if depth <= 0 or self.r(0.2):
            vs = self.vars_of(scope, BOOL)
            if vs and self.r(0.6):
                return self.pick(vs).name
            return self.pick(["true", "false"])
        d = depth - 1
        k = self.rng.randint(0, 5)
        if k <= 2:
            op = self.pick(["<", "<=", ">", ">=", "==", "!="])
            return f"({self.int_expr(scope, d)} {op} {self.int_expr(scope, d)})"
        if k == 3:
            op = self.pick(["&&", "||"])
            return f"({self.bool_expr(scope, d)} {op} {self.bool_expr(scope, d)})"
        if k == 4:
            return f"!{self.bool_expr(scope, d)}"
        ss = self.vars_of(scope, STR)
        if ss:
            s = self.pick(ss).name
            return f"{s}.{self.pick(['contains', 'starts_with', 'ends_with'])}(\"{self.pick(['a', 'b', 'x', ''])}\")"
        return f"({self.int_expr(scope, d)} == {self.int_expr(scope, d)})"

    def str_expr(self, scope, depth):
        if depth <= 0 or self.r(0.3):
            vs = self.vars_of(scope, STR)
            if vs and self.r(0.6):
                return self.pick(vs).name
            return '"' + "".join(self.pick("abxyz") for _ in range(self.rng.randint(0, 6))) + '"'
        d = depth - 1
        k = self.rng.randint(0, 3)
        if k == 0:
            vs = self.vars_of(scope, INT)
            if vs:
                return f'"<{{{self.pick(vs).name}}}>"'
        if k == 1:
            vs = self.vars_of(scope, STR)
            if len(vs) >= 1:
                a = self.pick(vs).name
                b = self.pick(vs).name
                return f'"{{{a}}}-{{{b}}}"'
        if k == 2:
            vs = self.vars_of(scope, STR)
            if vs:
                return f"{self.pick(vs).name}.{self.pick(['to_uppercase', 'reverse'])}()"
        return '"' + "".join(self.pick("abc") for _ in range(self.rng.randint(1, 4))) + '"'

    def value_of_var(self, v, scope, allow_move):
        """Use variable v as a value (possibly moving it)."""
        if self.is_copy(v.ty):
            return v.name
        if allow_move and v.depth == self.depth and not v.borrowed and self.r(0.3):
            v.alive = False
            return v.name
        return f"{v.name}.clone()"

    def struct_expr(self, t, scope, depth):
        s = self.struct(t.name)
        vs = [v for v in self.vars_of(scope, t) if not v.borrowed]
        if vs and self.r(0.4):
            return self.value_of_var(self.pick(vs), scope, allow_move=False)
        if depth > 0 and self.r(0.2):
            f = self.callable(t, scope)
            if f:
                return f
        if depth > 0 and self.r(0.1):
            return self.generic_wrap(t, scope, depth)
        args = ", ".join(f"{n}: {self.expr(ft, scope, max(depth - 1, 0))}" for n, ft in s.fields)
        return f"{s.name}({args})"

    def enum_expr(self, t, scope, depth):
        e = self.enum(t.name)
        vs = [v for v in self.vars_of(scope, t) if not v.borrowed]
        if vs and self.r(0.3):
            return self.value_of_var(self.pick(vs), scope, allow_move=False)
        if depth > 0 and self.r(0.1):
            return self.generic_wrap(t, scope, depth)
        vn, fs = self.pick(e.variants)
        if not fs:
            return f"{e.name}.{vn}"
        args = ", ".join(f"{n}: {self.expr(ft, scope, max(depth - 1, 0))}" for n, ft in fs)
        return f"{e.name}.{vn}({args})"

    def vec_expr(self, t, scope, depth):
        vs = [v for v in self.vars_of(scope, t) if not v.borrowed]
        if vs and self.r(0.3):
            return f"{self.pick(vs).name}.clone()"
        if depth > 0 and self.r(0.15):
            return self.generic_wrap(t, scope, depth)
        if t.elem == INT and depth > 0 and vs and self.r(0.25):
            # a lazy chain ending in to_vec
            v = self.pick(vs).name
            x = self.fresh("x")
            inner = scope + [Var(x, INT, False, 99)]
            if self.r(0.5):
                return f"{v}.map(|{x}| {self.bnd(self.int_expr(inner, 1))}).to_vec()"
            return f"{v}.filter(|{x}| {self.bool_expr(inner, 1)}).to_vec()"
        n = self.rng.randint(0, 5 if t.elem == INT else 3)
        if n == 0 and self.r(0.5):
            return "Vec.new()"
        elems = ", ".join(self.expr(t.elem, scope, max(depth - 1, 0)) for _ in range(max(n, 1)))
        return f"Vec.from([{elems}])"

    def generic_wrap(self, t, scope, depth):
        """The value goes through a generic function, so each type that reaches
        here gets its own instance, moving its arguments in and out."""
        d = max(depth - 1, 0)
        if self.r(0.5):
            return f"keep_g({self.expr(t, scope, d)})"
        return f"pick_g({self.bool_expr(scope, 1)}, {self.expr(t, scope, d)}, {self.expr(t, scope, d)})"

    def callable(self, ret, scope):
        """A call to an already-declared function returning `ret`."""
        cands = [f for f in self.funcs if f.ret == ret and not f.fallible and not f.optional]
        cands = [f for f in cands if all(m != "mutate" for _, _, m in f.params)]
        if not cands:
            return None
        f = self.pick(cands)
        args = []
        for pn, pt, mode in f.params:
            if mode == "take":
                args.append(self.expr(pt, scope, 1))
            else:
                vs = [v for v in self.vars_of(scope, pt)]
                if vs and self.r(0.7):
                    args.append(self.pick(vs).name)
                else:
                    args.append(self.expr(pt, scope, 1))
        return f"{f.name}({', '.join(args)})"

    # ---------- statements ----------
    def block(self, scope, n, indent, ret=None, in_loop=False):
        lines = []
        local = list(scope)
        self.depth += 1
        for _ in range(n):
            lines += self.stmt(local, indent, ret, in_loop)
        self.depth -= 1
        return lines

    def stmt(self, scope, indent, ret, in_loop):
        pad = "    " * indent
        k = self.rng.randint(0, 33)
        nest_ok = indent < 4
        if k >= 20:
            lines = self.stmt_more(k, scope, indent, ret, in_loop)
            if lines is not None:
                return lines
            return self.decl(scope, indent)
        if k <= 3:
            return self.decl(scope, indent)
        if k <= 5:
            return [f"{pad}h = mix(h, {self.int_expr(scope, 3)})"]
        if k == 6:
            muts = [v for v in scope if v.mutable and v.alive and v.ty == INT]
            if muts:
                v = self.pick(muts)
                if self.r(0.5):
                    return [f"{pad}{v.name} = {self.int_expr(scope, 3)}"]
                op = self.pick(["+=", "-="])
                return [f"{pad}{v.name} {op} {self.int_expr(scope, 2)}", f"{pad}{v.name} = {self.bnd(v.name)}"]
            return self.decl(scope, indent)
        if k == 7:
            # mutate a struct field
            cands = []
            for v in scope:
                if v.mutable and v.alive and not v.borrowed and v.ty.kind == "struct":
                    for n, ft in self.struct(v.ty.name).fields:
                        if ft.kind in ("int", "bool", "str"):
                            cands.append((v, n, ft))
            if cands:
                v, n, ft = self.pick(cands)
                return [f"{pad}{v.name}.{n} = {self.expr(ft, scope, 2)}"]
            return self.decl(scope, indent)
        if k == 8 and nest_ok:
            lines = [f"{pad}if {self.bool_expr(scope, 2)} {{"]
            lines += self.block(scope, self.rng.randint(1, 3), indent + 1, ret, in_loop)
            if self.r(0.5):
                lines.append(f"{pad}}} else {{")
                lines += self.block(scope, self.rng.randint(1, 3), indent + 1, ret, in_loop)
            lines.append(f"{pad}}}")
            return lines
        if k == 9 and nest_ok:
            i = self.fresh("i")
            lines = [f"{pad}for {i} in 0..{self.rng.randint(0, 6)} {{"]
            inner = scope + [Var(i, INT, False, 99)]
            lines += self.loop_body(inner, indent + 1, ret)
            lines.append(f"{pad}}}")
            return lines
        if k == 10 and nest_ok:
            vecs = [v for v in self.vars_of(scope, T("vec", elem=INT)) if not v.borrowed]
            if vecs:
                v = self.pick(vecs)
                x = self.fresh("x")
                v.borrowed = True
                lines = [f"{pad}for {x} in {v.name} {{"]
                lines += self.loop_body(scope + [Var(x, INT, False, 99)], indent + 1, ret)
                lines.append(f"{pad}}}")
                v.borrowed = False
                return lines
        if k == 11 and nest_ok:
            c = self.fresh("c")
            lines = [f"{pad}mut {c}: i64 = 0", f"{pad}while {c} < {self.rng.randint(0, 5)} {{"]
            lines.append(f"{pad}    {c} += 1")
            lines += self.loop_body(scope + [Var(c, INT, False, 99)], indent + 1, ret)
            lines.append(f"{pad}}}")
            return lines
        if k == 12:
            vecs = [v for v in self.vars_of(scope, T("vec", elem=INT)) if v.mutable and not v.borrowed]
            if vecs:
                v = self.pick(vecs)
                if self.r(0.7):
                    return [f"{pad}{v.name}.push({self.int_expr(scope, 2)})"]
                return [f"{pad}h = mix(h, {v.name}.pop() ?? 13)"]
            return self.decl(scope, indent)
        if k == 13 and nest_ok and self.enums:
            evs = [v for v in scope if v.alive and v.ty.kind == "enum"]
            if evs:
                v = self.pick(evs)
                e = self.enum(v.ty.name)
                lines = [f"{pad}match {v.name} {{"]
                for vn, fs in e.variants:
                    bs = [(self.fresh("b"), t) for _, t in fs]
                    binds = f"({', '.join(f'{fn} as {n}' for (fn, _), (n, _) in zip(fs, bs))})" if bs else ""
                    inner = scope + [Var(n, t, False, 99) for n, t in bs]
                    lines.append(f"{pad}    {e.name}.{vn}{binds} => {{")
                    lines += [f"{pad}        h = mix(h, {self.int_expr(inner, 2)})"]
                    lines.append(f"{pad}    }}")
                lines.append(f"{pad}}}")
                return lines
        if k == 14:
            return self.call_stmt(scope, indent)
        if k == 15:
            return [f'{pad}println("h={{h}}")']
        if k == 16:
            # closure
            f = self.fresh("cl")
            a = self.fresh("a")
            body = self.int_expr(scope + [Var(a, INT, False, 99)], 2)
            return [f"{pad}let {f} = |{a}: i64| {body}", f"{pad}h = mix(h, {f}({self.int_expr(scope, 1)}))"]
        if k == 17 and in_loop and self.r(0.3):
            return [f"{pad}if {self.bool_expr(scope, 1)} {{ {self.pick(['break', 'continue'])} }}"]
        if k == 18:
            # optional bind
            o = self.fresh("o")
            lines = [f"{pad}if opt_pos({self.int_expr(scope, 2)})? as {o} {{"]
            lines += self.block(scope + [Var(o, INT, False, 99)], 1, indent + 1, ret, in_loop)
            lines.append(f"{pad}}}")
            return lines
        if k == 19:
            # hash a struct/enum/vec var
            others = [v for v in scope if v.alive and v.ty.kind in ("struct", "enum", "vec", "str")]
            if others:
                v = self.pick(others)
                return [f"{pad}h = mix(h, {self.hash_expr(v.ty, v.name)})"]
        return self.decl(scope, indent)

    def stmt_more(self, k, scope, indent, ret, in_loop):
        pad = "    " * indent
        if k == 20:
            # write through a method's `mutate self`
            vs = [v for v in scope if v.mutable and v.alive and not v.borrowed and v.ty.kind == "struct"]
            if not vs:
                return None
            v = self.pick(vs)
            arg = self.int_expr(scope, 2)
            if re.search(rf"\b{v.name}\b", arg):
                return None
            return [f"{pad}{v.name}.bump({arg})"]
        if k == 21:
            return self.struct_vec_stmt(scope, indent, ret, in_loop)
        if k == 22 and self.structs:
            # a Heap box: allocated, read through, released by its ensure
            s = self.pick(self.structs)
            hp = self.fresh("hp")
            lines = [f"{pad}let {hp} = Heap({self.struct_expr(T('struct', s.name), scope, 2)})",
                     f"{pad}ensure drop({hp})",
                     f"{pad}h = mix(h, hash_{s.name}(*{hp}))"]
            ints = [n for n, t in s.fields if t == INT]
            if ints:
                lines.append(f"{pad}h = mix(h, (*{hp}).{self.pick(ints)})")
            return lines
        if k == 23:
            # build a tuple, then take it apart
            ta, tb = self.random_type(), self.random_type()
            t, a, b = self.fresh("t"), self.fresh("v"), self.fresh("v")
            lines = [f"{pad}let {t}: ({ta.rask()}, {tb.rask()}) = ({self.expr(ta, scope, 2)}, {self.expr(tb, scope, 2)})",
                     f"{pad}let ({a}, {b}) = {t}"]
            scope.append(Var(a, ta, False, self.depth))
            scope.append(Var(b, tb, False, self.depth))
            return lines
        if k == 24 and self.structs:
            # an optional of a moving type
            s = self.pick(self.structs)
            st = T("struct", s.name)
            o, b = self.fresh("o"), self.fresh("b")
            lines = [f"{pad}let {o}: {s.name}? = if {self.bool_expr(scope, 1)} {{ {self.struct_expr(st, scope, 2)} }} else {{ none }}",
                     f"{pad}if {o}? as {b} {{"]
            lines += self.block(scope + [Var(b, st, False, 99)], 1, indent + 1, ret, in_loop)
            lines.append(f"{pad}    h = mix(h, hash_{s.name}({b}))")
            lines.append(f"{pad}}}")
            return lines
        if k == 25 and indent < 4:
            c, lv = self.fresh("c"), self.fresh("v")
            lines = [f"{pad}mut {c}: i64 = 0",
                     f"{pad}let {lv}: i64 = loop {{",
                     f"{pad}    {c} += 1",
                     f"{pad}    if {c} > {self.rng.randint(0, 4)} || {self.bool_expr(scope, 1)} {{ break {self.int_expr(scope + [Var(c, INT, False, 99)], 2)} }}",
                     f"{pad}}}"]
            scope.append(Var(lv, INT, False, self.depth))
            return lines
        if k == 26:
            sb, sv = self.fresh("sb"), self.fresh("v")
            i = self.fresh("i")
            lines = [f"{pad}mut {sb} = StringBuilder.new()",
                     f"{pad}for {i} in 0..{self.rng.randint(0, 4)} {{",
                     f'{pad}    {sb}.push("{{{i}}}")',
                     f"{pad}    {sb}.push({self.str_expr(scope, 1)})",
                     f"{pad}}}",
                     f"{pad}let {sv} = {sb}.build()"]
            scope.append(Var(sv, STR, False, self.depth))
            return lines
        if k == 27 and indent < 4:
            # a task joined where it was spawned borrows from the frame
            hd = self.fresh("hd")
            body = self.int_expr(scope, 3)
            if self.r(0.5):
                return [f"{pad}using Multitasking {{",
                        f"{pad}    let {hd} = spawn {{ {body} }}",
                        f"{pad}    h = mix(h, {hd}.join()!)",
                        f"{pad}}}"]
            return [f"{pad}let {hd} = Thread.spawn {{ {body} }}",
                    f"{pad}h = mix(h, {hd}.join()!)"]
        if k == 28 and indent < 4:
            # a map, read only in ways that don't depend on its order
            m, i = self.fresh("m"), self.fresh("i")
            ii = scope + [Var(i, INT, False, 99)]
            lines = [f"{pad}mut {m}: Map<i64, i64> = Map.new()",
                     f"{pad}for {i} in 0..{self.rng.randint(0, 8)} {{",
                     f"{pad}    {m}[{i} % {self.rng.randint(1, 5)}] = {self.int_expr(ii, 2)}",
                     f"{pad}}}"]
            if self.r(0.5):
                lines.append(f"{pad}{m}.remove({self.rng.randint(0, 4)})")
            lines.append(f"{pad}h = mix(h, len_i({m}.len()))")
            lines.append(f"{pad}h = mix(h, {m}.get({self.int_expr(scope, 1)} % 5) ?? 23)")
            lines.append(f"{pad}h = mix(h, {self.bnd(f'{m}.values().sum()')})")
            return lines
        if k == 29:
            # a closure handed to a function
            a = self.fresh("a")
            body = self.bnd(self.int_expr(scope + [Var(a, INT, False, 99)], 2))
            return [f"{pad}h = mix(h, apply_f(|{a}: i64| {body}, {self.int_expr(scope, 1)}))"]
        if k == 30 and self.structs:
            return self.valued_stmt(scope, indent)
        if k == 31 and indent < 4:
            return self.shared_stmt(scope, indent)
        if k == 32:
            return self.rack_stmt(scope, indent)
        if k == 33 and indent < 4:
            return self.atomic_stmt(scope, indent)
        return None

    def valued_stmt(self, scope, indent):
        """Interface calls: monomorphized through a bound, and boxed as `any`."""
        pad = "    " * indent
        vs = [v for v in scope if v.alive and not v.borrowed and v.ty.kind == "vec" and v.ty.elem.kind == "struct"]
        if vs and self.r(0.5):
            return [f"{pad}h = mix(h, total_g({self.pick(vs).name}))"]
        dv, d = self.fresh("dv"), self.fresh("d")
        items = []
        for _ in range(self.rng.randint(1, 4)):
            st = self.pick(self.structs)
            items.append(f"{self.struct_expr(T('struct', st.name), scope, 2)} as any Valued")
        return [f"{pad}let {dv}: Vec<any Valued> = Vec.from([{', '.join(items)}])",
                f"{pad}for {d} in {dv} {{ h = mix(h, {d}.score()) }}"]

    def shared_stmt(self, scope, indent):
        """Threads push into one Shared vec; only order-free facts are read."""
        pad = "    " * indent
        sv = self.fresh("sh")
        n = self.rng.randint(1, 3)
        kind = self.pick(["new", "mutex"])
        lines = [f"{pad}let {sv} = Shared.{kind}(Vec.from([{self.int_expr(scope, 1)}]))"]
        # Each task captures only its clone and a precomputed i64, so it moves
        # nothing the rest of the program still uses; spawns sit back to back
        # because a handle can't outlive a later statement unjoined (E0882).
        tasks = []
        for _ in range(n):
            c, hd, xv = self.fresh("sc"), self.fresh("hd"), self.fresh("xv")
            lines.append(f"{pad}let {xv}: i64 = {self.int_expr(scope, 2)}")
            lines.append(f"{pad}let {c} = {sv}.clone()")
            tasks.append((c, hd, xv))
        hds = []
        for c, hd, xv in tasks:
            if self.r(0.5):
                lines.append(f"{pad}let {hd} = Thread.spawn {{ {c}.write().push({xv}) }}")
            else:
                lines.append(f"{pad}let {hd} = Thread.spawn {{ with {c}.write() as w {{ w.push({xv}); w.push(1) }} }}")
            hds.append(hd)
        for hd in hds:
            lines.append(f"{pad}{hd}.join()!")
        if self.r(0.5):
            lines.append(f"{pad}{sv}.write().push({self.int_expr(scope, 1)})")
        lines.append(f"{pad}h = mix(h, len_i({sv}.read().len()))")
        lines.append(f"{pad}h = mix(h, {self.bnd(f'{sv}.read().sum()')})")
        return lines

    def atomic_stmt(self, scope, indent):
        """Tasks apply one order-free op to the module atomic; main-thread ops are hashed."""
        pad = "    " * indent
        op = self.pick(["fetch_add", "fetch_sub", "fetch_max", "fetch_min", "fetch_and", "fetch_or", "fetch_xor"])
        order = self.pick(["", "", ", order: MemoryOrder.Relaxed", ", order: MemoryOrder.AcqRel"])
        lines = [f"{pad}ATOM.store({self.bnd(self.int_expr(scope, 1))})"]
        tasks = []
        for _ in range(self.rng.randint(1, 3)):
            xv, hd = self.fresh("xv"), self.fresh("hd")
            lines.append(f"{pad}let {xv}: i64 = {self.bnd(self.int_expr(scope, 2))}")
            tasks.append((xv, hd))
        for xv, hd in tasks:
            reps = self.rng.randint(1, 50)
            lines.append(f"{pad}let {hd} = Thread.spawn {{ for _ in 0..{reps} {{ ATOM.{op}({xv}{order}) }} }}")
        for _, hd in tasks:
            lines.append(f"{pad}{hd}.join()!")
        lines.append(f"{pad}h = mix(h, ATOM.load())")
        k = self.rng.randint(0, 2)
        if k == 0:
            lines.append(f"{pad}h = mix(h, ATOM.swap({self.bnd(self.int_expr(scope, 1))}))")
        elif k == 1:
            cur = self.pick(["ATOM.load()", self.int_atom(scope)])
            r = self.fresh("cx")
            lines.append(f"{pad}let {r} = ATOM.compare_exchange({cur}, {self.bnd(self.int_expr(scope, 1))})")
            lines.append(f"{pad}h = mix(h, match {r} {{ i64 as v => v + 1, CasFailed as f => f.found - 1 }})")
        lines.append(f"{pad}h = mix(h, ATOM.load())")
        return lines

    def rack_stmt(self, scope, indent):
        """A rack of linked nodes: write through a link, delete, take."""
        pad = "    " * indent
        r = self.fresh("rk")
        n = self.rng.randint(1, 4)
        links = [self.fresh("ln") for _ in range(n)]
        lines = [f"{pad}mut {r}: Rack<Node> = Rack.new()"]
        prev = "none"
        for ln in links:
            lines.append(f"{pad}let {ln} = {r}.insert(Node(v: {self.int_expr(scope, 1)}, next: {prev}))")
            prev = ln if self.r(0.7) else "none"
        a = self.pick(links)
        lines.append(f"{pad}{a}.v = {self.bnd(f'{a}.v * 3 + {self.int_atom(scope)}')}")
        nd = self.fresh("nd")
        lines.append(f"{pad}for {nd} in {r} {{ h = mix(h, {nd}.v + (if {nd}.next is none {{ 1 }} else {{ 2 }})) }}")
        if n > 1 and self.r(0.6):
            d = links[0]
            lines.append(f"{pad}{r}.delete({d})")
            links.remove(d)
            lines.append(f"{pad}for {nd} in {r} {{ h = mix(h, {nd}.v + (if {nd}.next is none {{ 3 }} else {{ 4 }})) }}")
        if self.r(0.5):
            t = self.pick(links)
            tv = self.fresh("tk")
            lines.append(f"{pad}let {tv} = {r}.take({t})")
            lines.append(f"{pad}h = mix(h, {tv}.v)")
        lines.append(f"{pad}h = mix(h, len_i({r}.len()))")
        return lines

    def struct_vec_stmt(self, scope, indent, ret, in_loop):
        pad = "    " * indent
        vs = [v for v in scope if v.alive and not v.borrowed and v.ty.kind == "vec" and v.ty.elem != INT]
        if not vs:
            return None
        v = self.pick(vs)
        s = self.struct(v.ty.elem.name)
        st = v.ty.elem
        k = self.rng.randint(0, 4)
        if k == 0 and v.mutable:
            return [f"{pad}{v.name}.push({self.struct_expr(st, scope, 2)})"]
        if k == 1 and v.mutable:
            e = self.fresh("e")
            return [f"{pad}if {v.name}.pop()? as {e} {{ h = mix(h, hash_{s.name}({e})) }}"]
        if k == 2 and v.mutable and indent < 4:
            # write one element in place
            e = self.fresh("e")
            v.borrowed = True
            inner = [w for w in scope if w is not v]
            writes = []
            for n, ft in s.fields:
                if ft == INT and self.r(0.6):
                    writes.append(f"{pad}        {e}.{n} = {self.bnd(f'{e}.{n} + {self.int_expr(inner, 1)}')}")
            if not writes:
                writes.append(f"{pad}        {e}.bump({self.int_expr(inner, 1)})")
            v.borrowed = False
            return ([f"{pad}if {v.name}.len() > 0 {{",
                     f"{pad}    with {v.name}[idx({self.int_expr(scope, 1)}, {v.name}.len())] as {e} {{"]
                    + writes + [f"{pad}    }}", f"{pad}}}"])
        if k == 3 and v.mutable and indent < 4:
            e = self.fresh("e")
            v.borrowed = True
            d = self.int_expr([w for w in scope if w is not v], 1)
            v.borrowed = False
            return [f"{pad}for mutate {e} in {v.name} {{", f"{pad}    {e}.bump({d})", f"{pad}}}"]
        if indent < 4:
            e = self.fresh("e")
            v.borrowed = True
            lines = [f"{pad}for {e} in {v.name} {{"]
            lines += self.loop_body(scope + [Var(e, st, False, 99)], indent + 1, ret)
            lines.append(f"{pad}    h = mix(h, {e}.val())")
            lines.append(f"{pad}}}")
            v.borrowed = False
            return lines
        return None

    def loop_body(self, scope, indent, ret):
        return self.block(scope, self.rng.randint(1, 3), indent, ret, in_loop=True)

    def decl(self, scope, indent):
        pad = "    " * indent
        ty = self.random_type()
        name = self.fresh()
        mutable = self.r(0.4)
        e = self.expr(ty, scope, 3)
        scope.append(Var(name, ty, mutable, self.depth))
        kw = "mut" if mutable else "let"
        ann = f": {ty.rask()}" if ty.kind in ("int", "vec") or self.r(0.3) else ""
        return [f"{pad}{kw} {name}{ann} = {e}"]

    def random_type(self):
        opts = [INT, INT, INT, BOOL, STR, T("vec", elem=INT)]
        opts += [T("struct", s.name) for s in self.structs] * 2
        opts += [T("enum", e.name) for e in self.enums]
        opts += [T("vec", elem=T("struct", s.name)) for s in self.structs]
        return self.pick(opts)

    def call_stmt(self, scope, indent):
        pad = "    " * indent
        if not self.funcs:
            return []
        f = self.pick(self.funcs)
        args = []
        used = set()
        for pn, pt, mode in f.params:
            if mode == "mutate":
                vs = [v for v in self.vars_of(scope, pt) if v.mutable and not v.borrowed and v.name not in used]
                if not vs:
                    return self.decl(scope, indent)
                mv = self.pick(vs)
                used.add(mv.name)
                args.append(f"mutate {mv.name}")
            elif mode == "take":
                vs = [v for v in self.vars_of(scope, pt) if not v.borrowed]
                if vs and self.r(0.5):
                    args.append(self.value_of_var(self.pick(vs), scope, allow_move=True))
                else:
                    args.append(self.expr(pt, scope, 1))
            else:
                vs = self.vars_of(scope, pt)
                if vs and self.r(0.7):
                    args.append(self.pick(vs).name)
                else:
                    args.append(self.expr(pt, scope, 1))
        # a var handed over as `mutate` can't also be read by another argument
        for m in used:
            others = [a for a in args if a != f"mutate {m}"]
            if any(re.search(rf"\b{m}\b", a) for a in others):
                return self.decl(scope, indent)
        call = f"{f.name}({', '.join(args)})"
        if f.ret is None:
            return [f"{pad}{call}"]
        if f.fallible:
            return [f"{pad}h = mix(h, {self.hash_expr(f.ret, f'({call} catch _ => {self.default(f.ret, scope)})')})"]
        if f.optional:
            return [f"{pad}h = mix(h, {call} ?? 17)"]
        return [f"{pad}h = mix(h, {self.hash_expr(f.ret, call)})"]

    def default(self, t, scope):
        return self.expr(t, scope, 0)

    # ---------- functions ----------
    def gen_func(self, i):
        name = f"fn{i}"
        params = []
        for j in range(self.rng.randint(0, 3)):
            pt = self.random_type()
            mode = "borrow"
            if not self.is_copy(pt) and self.r(0.3):
                mode = "take"
            elif pt.kind in ("int", "struct", "vec") and self.r(0.25):
                mode = "mutate"
            params.append((f"p{j}", pt, mode))
        kind = self.rng.randint(0, 5)
        fallible = kind == 0
        optional = kind == 1
        if kind == 2:
            ret = None
        elif fallible or optional:
            ret = INT
        else:
            ret = self.pick([INT, INT, BOOL, STR] + [T("struct", s.name) for s in self.structs])
        f = FuncDef(name, params, ret, fallible, optional)

        scope = []
        sig = []
        for pn, pt, mode in params:
            prefix = "" if mode == "borrow" else f"{mode} "
            sig.append(f"{prefix}{pn}: {pt.rask()}")
            v = Var(pn, pt, mode in ("mutate", "take"), 0)
            scope.append(v)
        rty = ""
        if ret is not None:
            rty = f" -> {ret.rask()}"
            if fallible:
                rty += " or FErr"
            if optional:
                rty += "?"
        lines = [f"func {name}({', '.join(sig)}){rty} {{", "    mut h: i64 = 1"]
        self.depth = 0
        body = self.block(scope, self.rng.randint(1, int(6 * self.size) + 1), 1, ret)
        lines += body
        # mutate params get a visible write so the caller sees a change
        for pn, pt, mode in params:
            if mode == "mutate" and pt == INT:
                lines.append(f"    {pn} = {self.bnd(f'{pn} + h')}")
            if mode == "mutate" and pt == T("vec", elem=INT):
                lines.append(f"    {pn}.push(h % 1000)")
        if ret is not None:
            alive = [v for v in scope if v.alive]
            if fallible:
                lines.append(f"    if h % 5 == 0 {{ return FErr.Small(code: h % 100) }}")
                lines.append(f"    if h % 7 == 0 {{ return FErr.Odd }}")
                lines.append(f"    return {self.bnd('h')}")
            elif optional:
                lines.append(f"    if h % 3 == 0 {{ return none }}")
                lines.append(f"    return {self.bnd('h')}")
            elif ret == INT:
                lines.append(f"    return {self.bnd(f'h + {self.int_expr(alive, 2)}')}")
            else:
                # the body's own checksum must not be lost
                hv = Var("h", INT, True, 0)
                lines.append(f"    return {self.expr(ret, alive + [hv], 2)}")
        lines.append("}")
        lines.append("")
        self.funcs.append(f)
        return lines

    def gen_main(self):
        lines = ["func main() {", "    mut h: i64 = 0"]
        self.depth = 0
        scope = []
        lines += self.block(scope, int(self.rng.randint(8, 25) * self.size), 1)
        lines.append('    println("final={h}")')
        lines.append("}")
        return lines

    def program(self):
        self.gen_types()
        prelude = [
            "// SPDX-License-Identifier: (MIT OR Apache-2.0)",
            f"// Generated by tools/fuzz/gen.py, seed {self.seed}",
            "import memory.{Heap, Rack, Link}",
            "import sync.{Shared, Atomic, MemoryOrder, CasFailed}",
            "import string.StringBuilder",
            "import thread.Thread",
            "",
            "func pick_g<T>(c: bool, take a: T, take b: T) -> T {",
            "    if c { return a }",
            "    return b",
            "}",
            "",
            "func apply_f(f: |i64| -> i64, x: i64) -> i64 {",
            "    return f(x)",
            "}",
            "",
            "func keep_g<T>(take x: T) -> T {",
            "    return x",
            "}",
            "",
            "func mix(h: i64, v: i64) -> i64 {",
            f"    return ((h * 31 + v) % {MOD} + {MOD}) % {MOD}",
            "}",
            "",
            "func len_i(n: usize) -> i64 {",
            "    return n.to<i64>()!",
            "}",
            "",
            "func idx(i: i64, n: usize) -> usize {",
            "    if n == 0 { return 0 }",
            "    return (i.abs() % len_i(n)).to<usize>()!",
            "}",
            "",
            "func opt_pos(x: i64) -> i64? {",
            "    if x > 0 { return x }",
            "    return none",
            "}",
            "",
            "func rec_f(n: i64) -> i64 {",
            "    if n <= 1 { return n }",
            f"    return (rec_f(n - 1) * 3 + rec_f(n - 2) + n) % {MOD}",
            "}",
            "",
            "const ATOM: Atomic<i64> = Atomic<i64>.new(0)",
            "",
            "interface Valued { func score(self) -> i64 }",
            "",
            "func total_g<T: Valued>(xs: Vec<T>) -> i64 {",
            "    mut a: i64 = 5",
            "    for x in xs { a = mix(a, x.score()) }",
            "    return a",
            "}",
            "",
            "struct Node { v: i64, next: Link<Node>? }",
            "",
            "func checked(x: i64) -> i64 or FErr {",
            "    if x % 2 == 0 { return x / 2 }",
            "    if x < 0 { return FErr.Small(code: x) }",
            "    return FErr.Odd",
            "}",
            "",
        ]
        out = prelude + self.emit_types() + self.emit_hash_fns() + self.emit_valued()
        for i in range(self.rng.randint(1, int(5 * self.size) + 1)):
            out += self.gen_func(i)
        out += self.gen_main()
        return "\n".join(out) + "\n"


def generate(seed, size=1.0):
    g = Gen(seed, size)
    g.depth = 0
    return g.program()


if __name__ == "__main__":
    seed = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    size = float(sys.argv[2]) if len(sys.argv) > 2 else 1.0
    sys.stdout.write(generate(seed, size))
