#!/usr/bin/env python3
"""Pick a fixed set of indoor COCO val2017 photos: people at three sizes
(height of the tallest person in the picture) and scenes without people.
Usage: select_coco.py annotations.zip out_dir   -> out_dir/truth.json, urls.txt"""
import json, random, sys, zipfile
from collections import defaultdict

INDOOR = {62, 63, 67, 72, 73, 76, 78, 82, 84, 85}   # chair couch table tv laptop keyboard microwave fridge book clock
BAGS = {27, 31, 33}                                  # backpack handbag suitcase
SIZES = {'far': (0.10, 0.25), 'middle': (0.25, 0.50), 'near': (0.50, 1.01)}

data = json.load(zipfile.ZipFile(sys.argv[1]).open('annotations/instances_val2017.json'))
objects = defaultdict(list)
for a in data['annotations']:
    objects[a['image_id']].append(a)
groups = defaultdict(list)
for im in data['images']:
    objs = objects[im['id']]
    cats = {a['category_id'] for a in objs}
    people = [a for a in objs if a['category_id'] == 1]
    if not people:
        if cats & (INDOOR | BAGS):
            groups['empty'].append((im, []))
    elif cats & INDOOR and not any(a['iscrowd'] for a in people):
        w, h = im['width'], im['height']
        boxes = [[y / h, x / w, (y + bh) / h, (x + bw) / w] for x, y, bw, bh in (a['bbox'] for a in people)]
        tallest = max(b[2] - b[0] for b in boxes)
        for name, (lo, hi) in SIZES.items():
            if lo <= tallest < hi:
                groups[name].append((im, boxes))
random.seed(1)
truth, urls = {}, []
for name, n in (('far', 25), ('middle', 25), ('near', 25), ('empty', 40)):
    print(name, 'candidates', len(groups[name]))
    for im, boxes in random.sample(groups[name], n):
        f = f"coco-{name}-{im['file_name']}"
        truth[f] = boxes
        urls.append(f"url = http://images.cocodataset.org/val2017/{im['file_name']}\noutput = photos/{f}")
json.dump(truth, open(sys.argv[2] + '/truth.json', 'w'))
open(sys.argv[2] + '/curl.cfg', 'w').write('\n'.join(urls))
