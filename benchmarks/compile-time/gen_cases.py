"""Generate the scaling cases for the compile-time gate.

    gen_cases.py diamond LAYERS OUT_DIR    layered import graph, 2 modules of 10
                                           functions per layer, each importing
                                           both modules of the layer below
    gen_cases.py samename CLASSES OUT_DIR  generic classes that all define a
                                           method with the same name
    gen_cases.py strmatch ARMS OUT_DIR     one match on a string with ARMS
                                           literal arms
"""
import os
import sys


def diamond(k, d):
    for layer in range(k):
        for side in "ab":
            imps = "" if layer == 0 else f'import "./l{layer-1}a"\nimport "./l{layer-1}b"\n'
            body = "".join(
                f"fun f{layer}{side}{i}(x: int) -> int {{\n    return x * {i} + {layer}\n}}\n"
                for i in range(10)
            )
            with open(f"{d}/l{layer}{side}.rv", "w", newline="\n") as f:
                f.write(imps + "\n" + body)
    with open(f"{d}/main.rv", "w", newline="\n") as f:
        f.write(f'import "./l{k-1}a"\nimport "./l{k-1}b"\n\nfun main() {{\n    print(1)\n}}\n')


def samename(n, d):
    out = []
    for i in range(n):
        out.append(f"class Box{i}[T] {{\n    v: T\n\n    fun get(self) -> T = self.v\n}}\n")
        calls = "".join("    s += b.get()\n" for _ in range(5))
        out.append(f"fun use{i}() -> int {{\n    let b = Box{i}({i})\n    var s = 0\n{calls}    return s\n}}\n")
    total = "".join(f"    t += use{i}()\n" for i in range(n))
    out.append(f"fun main() {{\n    var t = 0\n{total}    print(t)\n}}\n")
    with open(f"{d}/main.rv", "w", newline="\n") as f:
        f.write("\n".join(out))


def strmatch(n, d):
    arms = "".join(f'        case "s{i}" {{ return {i} }}\n' for i in range(n))
    with open(f"{d}/main.rv", "w", newline="\n") as f:
        f.write(
            "fun cls(x: str) -> int {\n    match x {\n" + arms
            + "        case _ { return -1 }\n    }\n}\n\n"
            + 'fun main() {\n    print(cls("s1500"))\n}\n'
        )


def main():
    kind, n, d = sys.argv[1], int(sys.argv[2]), sys.argv[3]
    os.makedirs(d, exist_ok=True)
    {"diamond": diamond, "samename": samename, "strmatch": strmatch}[kind](n, d)


main()
