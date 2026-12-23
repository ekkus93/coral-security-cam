#!/usr/bin/env python3
"""Score compare_models output. Usage: score_models.py truth.json results.tsv...
A picture with people counts as found if a detection overlaps a real person
(IoU >= 0.4); a picture without people is a false alarm if anything is found."""
import json, math, sys
from collections import defaultdict

truth = json.load(open(sys.argv[1]))
OWN_PERSON = [[0.04, 0.27, 0.99, 0.93]]
def iou(a, b):
    h, w = min(a[2], b[2]) - max(a[0], b[0]), min(a[3], b[3]) - max(a[1], b[1])
    if h <= 0 or w <= 0: return 0
    area = lambda r: (r[2] - r[0]) * (r[3] - r[1])
    return h * w / (area(a) + area(b) - h * w)
def usable(boxes):
    """Whether there is at least one person, and all of them have a real box."""
    ok = lambda b: isinstance(b, list) and len(b) == 4 and all(type(x) in (int, float) and math.isfinite(x) for x in b) and b[0] < b[2] and b[1] < b[3]
    return isinstance(boxes, list) and len(boxes) > 0 and all(map(ok, boxes))
scores, ms, seen = defaultdict(lambda: defaultdict(list)), {}, set()
photos, bad = set(), defaultdict(list)
for path in sys.argv[2:]:
    for line in open(path):
        p = line.rstrip('\n').split('\t')
        if p[0] == '#':
            try:
                if not 0 < float(p[3]) < math.inf: raise ValueError
                ms[p[1]] = (p[2], float(p[3]))
            except (IndexError, ValueError): print(f'{path}: unusable line: {line.strip()}', file=sys.stderr)
            continue
        if len(p) != 4: continue
        model, method, photo, dets = p
        group = '-'.join(photo.split('-')[:2])
        seen.add((model, method))
        if (model, method, photo) in photos: bad[model, method].append(f'{photo} is there twice')
        photos.add((model, method, photo))
        try:
            dets = [list(map(float, d.split())) for d in dets.split(';') if d]
            if not all(len(d) == 5 and all(map(math.isfinite, d)) and 0 <= d[0] <= 1 for d in dets): raise ValueError
        except ValueError:
            bad[model, method].append(f'unusable detection in {photo}')
            continue
        if group in ('coco-far', 'coco-middle', 'coco-near') and not usable(truth.get(photo)):
            bad[model, method].append(f'no known people in {photo}')
            continue
        people = OWN_PERSON if group == 'own-people' else truth.get(photo, [])
        if people: dets = [d for d in dets if any(iou(d[1:], t) >= 0.4 for t in people)]
        scores[model, method][group].append(max((d[0] for d in dets), default=0))
GROUPS = {'coco-far': 25, 'coco-middle': 25, 'coco-near': 25, 'coco-empty': 40, 'own-people': 10, 'own-empty': 20}
def problems(model, method, groups):
    """What is missing for a fair comparison."""
    found = [] if model in ms else ['no line with its time']
    return found + bad[model, method][:3] + [f'{len(groups.get(g, []))} of {n} photos "{g}"' for g, n in GROUPS.items() if len(groups.get(g, [])) != n]
for model, method in sorted(seen):
    if p := problems(model, method, scores[model, method]):
        print(f"left out {model} ({method}): {', '.join(p)}", file=sys.stderr)
        del scores[model, method]
for model in sorted(set(ms) - {m for m, _ in seen}): print(f'left out {model}: no results', file=sys.stderr)
if not scores: sys.exit('nothing to compare: no model has complete results')
rate = lambda v, t: sum(s >= t for s in v)
print('threshold chosen per model: lowest with at most 2 false alarms in the 40 COCO photos without people')
print(f"{'model':46}{'resize':9}{'ms':>6} {'thr':>5} |{'far/25':>7}{'mid/25':>7}{'near/25':>8}{'own/10':>7} |{'own empty false/20':>19} | at 0.5: far mid near / false coco, own")
for (model, method), g in sorted(scores.items(), key=lambda x: (ms[x[0][0]][1], x[0][1])):
    empty = sorted(g['coco-empty'], reverse=True)
    t = empty[2] + 0.001
    f = [rate(g['coco-' + n], t) for n in ('far', 'middle', 'near')]
    h = [rate(g['coco-' + n], 0.5) for n in ('far', 'middle', 'near')]
    print(f"{model[:44]:46}{method:9}{ms[model][1]:6.0f} {t:5.2f} |{f[0]:7}{f[1]:7}{f[2]:8}{rate(g['own-people'], t):7} |{rate(g['own-empty'], t):19} | {h[0]:10}{h[1]:4}{h[2]:5} / {rate(g['coco-empty'], .5):4}{rate(g['own-empty'], .5):4}   own empty max {max(g['own-empty']):.2f}, own person min {min(g['own-people']):.2f}")
print('\nsweep: found far/middle/near (of 25 each) | false alarms COCO (of 40), own photos (of 20)')
for (model, method), g in sorted(scores.items()):
    if method != 'average': continue
    cells = [f"{t:.2f}: {rate(g['coco-far'], t)}/{rate(g['coco-middle'], t)}/{rate(g['coco-near'], t)} | {rate(g['coco-empty'], t)}, {rate(g['own-empty'], t)}" for t in (.25, .3, .35, .4, .45, .5, .55, .6)]
    print(model.split('_coco')[0] + '\n   ' + '\n   '.join(cells))
