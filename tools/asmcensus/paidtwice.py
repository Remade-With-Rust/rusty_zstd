"""paidtwice.py <a.s> <regex>...: per natural loop, stack traffic by KIND and repeats in straight runs."""
import sys, re, glob
sys.path.insert(0, __import__('os').path.dirname(__import__('os').path.abspath(__file__)))
from cfg import symbol_bodies, instrs, blocks_of, natural_loops
MEM = re.compile(r'(-?\w*)\((%[a-z0-9]+)?(?:,(%[a-z0-9]+))?(?:,(\d))?\)')
FAM = {}
for a in 'abcd':
    for r in (f'r{a}x', f'e{a}x', f'{a}x', f'{a}l', f'{a}h'): FAM[r] = f'r{a}x'
for a in ('si', 'di', 'bp', 'sp'):
    for r in (f'r{a}', f'e{a}', a, f'{a}l'): FAM[r] = f'r{a}'
for n in range(8, 16):
    for s in ('', 'd', 'w', 'b'): FAM[f'r{n}{s}'] = f'r{n}'
fam = lambda r: FAM.get(r.lstrip('%'), r.lstrip('%'))
NOWRITE = re.compile(r'^(cmp|test|bt[lqw]|j|push|ret|prefetch|ucomi|vucomi|vptest|ptest)')
def split(t):
    p = t.split('#')[0].split(None, 1)
    ops, d, cur = [], 0, ''
    for ch in (p[1] if len(p) > 1 else ''):
        if ch == '(': d += 1
        if ch == ')': d -= 1
        if ch == ',' and d == 0: ops.append(cur.strip()); cur = ''
        else: cur += ch
    if cur.strip(): ops.append(cur.strip())
    return p[0], ops
stack = lambda o: '(' in o and re.search(r'\(%r[sb]p\)$', o)
for sym, body in symbol_bodies(sys.argv[1], [re.compile(p) for p in sys.argv[2:]], False).items():
    blocks = blocks_of(instrs(body)); loops = natural_loops(blocks)
    short = re.sub(r'^_R\w*?(compressed|huffman|xxh64|encode|fse)\d+', r'\1::', sym)[:44]
    for h, bs in sorted(loops.items(), key=lambda kv: len(kv[1])):
        inner = not any(o != h and o in bs for o in loops)
        R, W, n, copies, consts, twice = {}, {}, 0, 0, 0, []
        for b in sorted(bs):
            seen = {}
            for t in blocks[b][1]:
                m, ops = split(t); n += 1
                if not ops: seen = {} if m.startswith('call') else seen; continue
                dst = ops[-1]; writes = not NOWRITE.match(m)
                for i, o in enumerate(ops):
                    if stack(o):
                        w = i == len(ops) - 1 and writes and len(ops) > 1 or (len(ops) == 1 and m[:3] in ('inc', 'dec', 'neg', 'not'))
                        rd = not w or not m.startswith(('mov', 'vmov'))
                        if w: W[o] = W.get(o, 0) + 1
                        if rd and m[:3] != 'lea': R[o] = R.get(o, 0) + 1
                if re.match(r'^mov[lq]$', m) and len(ops) == 2 and ops[0].startswith('%') and dst.startswith('%'): copies += 1
                if (m.startswith('mov') and ops[0].startswith('$') and dst.startswith('%')) or (m.startswith('xor') and len(ops) == 2 and ops[0] == ops[1]): consts += 1
                src = ops[0] if m.startswith('mov') and len(ops) == 2 and '(' in ops[0] and dst.startswith('%') else None
                if src:
                    if (m, src) in seen: twice.append(f'{m} {src}')
                    seen[(m, src)] = 1
                if writes and '(' in dst: seen = {k: v for k, v in seen.items() if stack(k[1]) and k[1] != dst} if not stack(dst) else {k: v for k, v in seen.items() if k[1] != dst}
                elif writes and dst.startswith('%'):
                    f = fam(dst); seen = {k: v for k, v in seen.items() if f not in [fam(x) for x in re.findall(r'%[a-z0-9]+', k[1])]}
                if m.startswith('call'): seen = {}
        inv = sum(c for s, c in R.items() if s not in W); car = sum(c for s, c in R.items() if s in W); dead = sum(c for s, c in W.items() if s not in R)
        if n >= 12: print(f'{short:<45}{blocks[h][0]:<12}{"in" if inner else "out":<4}{n:>5} instr | reads: fixed {inv:>3} changing {car:>3} | writes {sum(W.values()):>3} (never read here {dead}) | copies {copies:>3} consts {consts:>3} | loaded twice {len(twice)}')
