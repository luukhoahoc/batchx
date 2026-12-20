"""Matched Vite edits. Set PATCHLOOM to the pinned executable, not a PATH entry.

PATCHLOOM=/path/to/patchloom uv run --with tiktoken python bench/each_bench.py --repo /path/to/vite --out bench/each
Use --check for untimed byte checks on a busy host. Timings require an idle machine.
"""
import argparse
import hashlib
import json
import os
import random
import shlex
import shutil
import statistics
import tempfile
from pathlib import Path

if __package__:
    from . import bench as b
else:
    import bench as b

CASES = [('S3', 25, 2, 'replace'), ('S4', 100, 1, 'replace'),
         ('I1', 25, 2, 'insert'), ('I2', 100, 1, 'insert'),
         ('X1', 100, 1, 'replace'), ('X2', 100, 1, 'replace'), ('X6', 20, 5, 'replace')]
SEEDS = (20261213, 20261214)
WARM = 'python-skill (warm kernel)'


def compact(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(',', ':'))


def scenario(repo, case, seed, grouped_order=False):
    sid, k, m, kind = case
    original = b.build_spec(repo, k, m, seed, kind)
    files, expected, spec = {}, {}, []
    for i, (rel, ops) in enumerate(original):
        files[rel] = (repo / rel).read_bytes()
        source = files[rel].decode()
        short = []
        for old, new, count in ops:
            first = old.split('\n')[0]
            if not first or source.find(first) < 0 or source.find(first, source.find(first) + 1) >= 0 or count != 1:
                raise ValueError(f'not a unique first line: {rel}')
            replacement = new if kind == 'insert' else new.split('\n')[0]
            if sid in ('X1', 'X3', 'X6'):
                replacement = '// removed'
            if sid == 'X2':
                replacement = f'// removed {i}'
            if sid in ('X4', 'X5'):
                replacement = '// ' + hashlib.sha256(rel.encode()).hexdigest()[:32]
            short.append((first, replacement, 1))
        if sid in ('X3', 'X4'):
            sparse = f'project_{i}/src/{Path(rel).name}'
            files[sparse] = files.pop(rel)
            rel = sparse
        # S and I keep the original oracle, even though the request uses just one line.
        oracle = ops if not sid.startswith('X') else short
        expected[rel] = b.apply_ops(source, oracle).encode()
        if expected[rel] == files[rel] or b.apply_ops(source, short).encode() != expected[rel]:
            raise ValueError(f'wrong edit: {rel}')
        spec.append((rel, short))
    if grouped_order:
        # One op per independent file. All competitors receive this same order.
        spec.sort(key=lambda entry: str(Path(entry[0]).parent))
    return files, expected, spec


def each(spec, root):
    groups = {}
    for rel, ops in spec:
        for old, new, count in ops:
            op = b.op_dict(old, new, count, insert=True)
            del op['old']
            action, = op.items()
            indent = old[:len(old) - len(old.lstrip(' \t'))]
            if new.startswith(old + '\n' + indent):
                action = ('below', new[len(old) + 1 + len(indent):])
            groups.setdefault(action, []).append([rel, old])
    body = compact(dict(root=str(root), each=[{key: value, 'at': at} for (key, value), at in groups.items()],
                        verify=[b.VERIFY]))
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def grouped(spec, root, flat=False):
    groups = []
    for rel, ops in spec:
        path = Path(rel)
        directory = str(path.parent)
        for old, new, count in ops:
            if count != 1:
                raise ValueError('replace requires a single match')
            if flat or not groups or groups[-1][0] != directory:
                groups.append([directory, []])
            groups[-1][1].append([path.name, old, new])
    body = compact(dict(root=str(root), replace=groups, verify=[b.VERIFY]))
    decoded = [(str(Path(d) / name), old, new) for d, rows in json.loads(body)['replace']
               for name, old, new in rows]
    if decoded != [(str(Path(rel)), old, new) for rel, ops in spec for old, new, _ in ops]:
        raise ValueError('grouping changed operation order')
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def patchloom(spec, strict):
    # insert_after starts a new line in tx 0.37.11. Inline suffixes require new.
    ops = []
    for rel, steps in spec:
        for old, new, _ in steps:
            op = dict(op='replace', path=rel, old=old)
            if new.startswith(old + '\n'):
                op['insert_after'] = new[len(old) + 1:]
            else:
                op['new'] = new
            if strict:
                op.update(unique=True, require_change=True)
            ops.append(op)
    flags = ' --contain' if strict else ''
    text = f"patchloom tx - --apply{flags} <<'EOF' && {b.VERIFY}\n{compact(dict(operations=ops))}\nEOF"
    return text, text.replace('patchloom', shlex.quote(b.PATCHLOOM), 1)


def load(ctx):
    current = os.getloadavg()[0]
    ctx.peak = max(ctx.peak, current)
    if not ctx.check and current > 6:
        print(f'discard: load {current:.2f}', flush=True)
        raise SystemExit(75)
    return current


def measure(ctx, case, seed):
    files, expected, spec = scenario(ctx.repo, case, seed, ctx.grouped)
    base = b.make_fixture(ctx.work, files)
    names = ['each', 'batchx-json-compact-after', WARM]
    if ctx.grouped:
        names += ['replace', 'singletons']
    if ctx.control:
        names.append('each-control')
    if b.PATCHLOOM:
        names += ['tx', 'strict']
    rows = {name: dict(emit=b.tok(b.GENERATORS[name][1](spec, b.LABEL_ROOT)[0]), ok=True) for name in names}
    times = {name: [] for name in names}
    rng = random.Random(seed)
    for i in range(ctx.warmup + ctx.runs):
        rng.shuffle(names)
        for name in names:
            load(ctx)
            root = b.clone_fixture(base, ctx.work)
            if name == 'each-control':
                _, payload = each(spec, root)
                ms, result = b.timed([str(ctx.control), 'apply'], stdin=payload)
                rc, out, err = result.returncode, result.stdout, result.stderr
            else:
                ms, rc, out, err = b.run_approach(name, spec, root, ctx.work)
            wrong = [rel for rel, target in expected.items() if (root / rel).read_bytes() != target]
            if rc or wrong:
                raise RuntimeError((case[0], seed, name, rc, wrong[:3], err[:200]))
            if i == ctx.warmup:
                rows[name]['read'] = b.tok((out + err).replace(str(root), b.LABEL_ROOT))
            if not ctx.check and i >= ctx.warmup:
                times[name].append(ms)
            shutil.rmtree(root.parent)
    shutil.rmtree(base.parent)
    if not ctx.check:
        for name, values in times.items():
            rows[name].update(ms=statistics.median(values), ms_max=max(values), samples=values)
    print(seed, case[0], {name: (row['emit'], round(row['ms'], 2) if 'ms' in row else None) for name, row in rows.items()}, flush=True)
    return dict(id=case[0], seed=seed, files=len(files), ops=sum(len(ops) for _, ops in spec), rows=rows)


def hazard(ctx):
    results = {}
    for problem, target in [('stale', 'missing'), ('ambiguous', 'three'), ('duplicate', 'one'), ('overlap', 'aa')]:
        files = {'a': b'one\n', 'b': b'three three\n'}
        if problem == 'overlap':
            files['b'] = b'aaa\n'
        other = './a' if problem == 'duplicate' else 'b'
        spec = [('a', [('one', 'one\nextra', 1)]), (other, [(target, target + '\nextra', 1)])]
        results[problem] = {}
        for name in ['each', WARM] + (['replace'] if ctx.grouped else []) + (['tx', 'strict'] if b.PATCHLOOM else []):
            root = b.make_fixture(ctx.work, files)
            _, rc, out, _ = b.run_approach(name, spec, root, ctx.work)
            changed = sum((root / rel).read_bytes() != initial for rel, initial in files.items())
            results[problem][name] = dict(exit=rc, changed=changed)
            if name in ('each', 'replace'):
                kind = {'duplicate': 'duplicate_target', 'overlap': 'overlapping_matches'}.get(problem, 'count_mismatch')
                if rc != 2 or changed or json.loads(out)['errors'][0]['kind'] != kind:
                    raise RuntimeError((problem, rc, changed, out[:150]))
            shutil.rmtree(root.parent)
    return results


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--repo', required=True, type=Path)
    ap.add_argument('--out', required=True, type=Path)
    ap.add_argument('--grouped', action='store_true', help='X1/X2 and sparse path controls only')
    ap.add_argument('--check', action='store_true')
    ap.add_argument('--quick', action='store_true')
    ap.add_argument('--binary', type=Path, default=b.HERE.parent / 'target/release/batchx')
    ap.add_argument('--control', type=Path, help='optional previous batchx binary supporting below')
    ap.add_argument('--cases', default='', help='comma-separated case ids to run, e.g. X1,X6')
    ctx = ap.parse_args()
    if ctx.grouped and (not ctx.control or not os.environ.get('PATCHLOOM')):
        ap.error('--grouped requires --control and PATCHLOOM')
    if ctx.control:
        ctx.control = ctx.control.resolve(strict=True)
    ctx.repo = ctx.repo.resolve()
    b.BATCHX = str(ctx.binary.resolve(strict=True))
    b.PATCHLOOM = os.environ.get('PATCHLOOM')
    if b.PATCHLOOM:
        b.PATCHLOOM = str(Path(b.PATCHLOOM).resolve(strict=True))
    if not b.TOKENIZER.startswith('tiktoken'):
        raise SystemExit('tiktoken required')
    ctx.repo_label, ctx.seed = 'vite', SEEDS
    ctx.runs, ctx.warmup = (1, 0) if ctx.check else ((3, 1) if ctx.quick else (15, 2))
    ctx.peak = 0
    start = load(ctx)
    if not ctx.check and start >= 3:
        raise SystemExit(75)
    env = b.env_info(ctx)
    env.update(binary_sha256=hashlib.sha256(ctx.binary.read_bytes()).hexdigest(), pool=len(b.candidates(ctx.repo)))
    if ctx.check:
        env['runs'] = 'untimed byte checks only'
    if ctx.control:
        env['control_sha256'] = hashlib.sha256(ctx.control.read_bytes()).hexdigest()
    b.GENERATORS['each-control'] = b.GENERATORS['each'] = ('batchx', each)
    b.GENERATORS['tx'] = ('patchloom', lambda spec, root: patchloom(spec, False))
    b.GENERATORS['strict'] = ('patchloom', lambda spec, root: patchloom(spec, True))
    chosen = set(ctx.cases.split(',')) if ctx.cases else None
    cases_to_run = [case for case in CASES if chosen is None or case[0] in chosen]
    if ctx.grouped:
        cases_to_run = [case for case in cases_to_run if case[0].startswith('X')]
        cases_to_run += [c for c in [('X3', 100, 1, 'replace'), ('X4', 100, 1, 'replace'), ('X5', 100, 1, 'replace')]
                         if chosen is None or c[0] in chosen]
        b.GENERATORS['replace'] = ('batchx', grouped)
        b.GENERATORS['singletons'] = ('batchx', lambda spec, root: grouped(spec, root, True))
        env['patchloom_sha256'] = hashlib.sha256(Path(b.PATCHLOOM).read_bytes()).hexdigest()
        env['rayon_threads'] = os.getenv('RAYON_NUM_THREADS', 'default')
    with tempfile.TemporaryDirectory(prefix='bx-each-') as tmp:
        ctx.work = Path(tmp)
        failures = hazard(ctx)
        cases = [measure(ctx, case, seed) for seed in SEEDS for case in cases_to_run]
    env.update(load_start=start, load_end=load(ctx), load_peak=ctx.peak)
    if hashlib.sha256(ctx.binary.read_bytes()).hexdigest() != env['binary_sha256']:
        raise RuntimeError('binary changed during run')
    if ctx.grouped and (hashlib.sha256(ctx.control.read_bytes()).hexdigest() != env['control_sha256']
                        or hashlib.sha256(Path(b.PATCHLOOM).read_bytes()).hexdigest() != env['patchloom_sha256']):
        raise RuntimeError('baseline changed during run')
    ctx.out.mkdir(parents=True, exist_ok=True)
    result = dict(env=env, cases=cases, hazards=failures)
    (ctx.out / 'results.json').write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')


if __name__ == '__main__':
    main()
