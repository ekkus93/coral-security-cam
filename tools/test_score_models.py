#!/usr/bin/env python3
"""Tests score_models.py with made-up results: python3 tools/test_score_models.py"""
import json, os, subprocess, sys, tempfile, unittest

HERE = os.path.dirname(os.path.abspath(__file__))
GROUPS = {'coco-far': 25, 'coco-middle': 25, 'coco-near': 25, 'coco-empty': 40, 'own-people': 10, 'own-empty': 20}
BOX = '0.04 0.27 0.99 0.93'

def results(model, skip=(), counts={}, time=True):
    lines = [f'#\t{model}\t300x300\t12.5'] if time else []
    for g, n in GROUPS.items():
        if g in skip: continue
        for i in range(counts.get(g, n)):
            score = 0.1 + i / 100 if g.endswith('empty') else 0.8
            for method in ('nearest', 'average'): lines.append(f'{model}\t{method}\t{g}-{i}.jpg\t{score:.3f} {BOX}')
    return '\n'.join(lines) + '\n'

class Score(unittest.TestCase):
    def run_it(self, text, change={}, raw=None):
        with tempfile.TemporaryDirectory() as d:
            truth = {f'{g}-{i}.jpg': [[0.04, 0.27, 0.99, 0.93]] for g in ('coco-far', 'coco-middle', 'coco-near') for i in range(25)}
            truth.update(change)
            with open(f'{d}/truth.json', 'w') as f: f.write(raw or json.dumps(truth))
            with open(f'{d}/r.tsv', 'w') as f: f.write(text)
            r = subprocess.run([sys.executable, f'{HERE}/score_models.py', f'{d}/truth.json', f'{d}/r.tsv'], capture_output=True, text=True)
            self.assertNotIn('Traceback', r.stderr)
            return r

    def test_complete(self):
        r = self.run_it(results('good'))
        self.assertEqual((r.returncode, r.stderr), (0, ''))
        row = next(l for l in r.stdout.splitlines() if l.startswith('good') and 'average' in l)
        self.assertEqual(row.split(), 'good average 12 0.47 | 25 25 25 10 | 0 | 25 25 25 / 0 0 own empty max 0.29, own person min 0.80'.split())
        self.assertIn('0.25: 25/25/25 | 25, 5', r.stdout)

    def test_incomplete(self):
        for text, why in [(results('m', time=False), 'no line with its time'), (results('m', skip=['own-people', 'own-empty']), '0 of 10 photos "own-people"'),
                          (results('m', counts={'coco-empty': 1}), '1 of 40 photos "coco-empty"'), ('#\tm\t300x300\t12\n', 'm: no results'),
                          ('#\tm\n', 'unusable line'), ('', 'nothing to compare')]:
            r = self.run_it(text)
            self.assertEqual((r.returncode, r.stdout), (1, ''))
            self.assertIn(why, r.stderr)

    def test_invalid(self):
        good = results('m')
        for text, why in [(good.replace('coco-near-1.jpg', 'coco-near-2.jpg'), 'coco-near-2.jpg is there twice'), (good.replace('12.5', 'nan'), 'unusable line'), (good.replace('12.5', 'inf'), 'unusable line'),
                          (good.replace('12.5', '-1'), 'unusable line'), (good.replace(BOX, '0.04 0.27'), 'unusable detection in coco-far-0.jpg'), (good.replace('0.800 ', 'nan '), 'unusable detection'),
                          (good.replace('0.800 ', 'x '), 'unusable detection'), (good.replace(' 0.93', ' inf'), 'unusable detection')]:
            r = self.run_it(text)
            self.assertEqual((r.returncode, r.stdout), (1, ''), why)
            self.assertIn(why, r.stderr)
        # only one of the two resize methods
        r = self.run_it('\n'.join(l.replace('0.800 ', 'x ') if '\tnearest\t' in l else l for l in good.split('\n')))
        self.assertEqual(r.returncode, 0)
        self.assertTrue('left out m (nearest)' in r.stderr and '(average)' not in r.stderr)

    def test_unknown_people(self):
        good = results('m')
        missed = good.replace('0.800 ' + BOX, '', 1).replace('coco-far-0.jpg', 'coco-far-unknown.jpg', 1)
        for text, change, photo in [(missed, {}, 'coco-far-unknown.jpg')] + [(good, {'coco-near-3.jpg': b}, 'coco-near-3.jpg') for b in ([], None, [[0, 0, 0, 0]], [[0, 0, 1]], [['x', 0, 1, 1]])]:
            r = self.run_it(text, change)
            self.assertIn(f'left out m (nearest): no known people in {photo}', r.stderr)
            self.assertEqual('(average)' in r.stderr, text is good)
            self.assertEqual(r.returncode, 1 if text is good else 0)
        # photos without people may be listed as such, or not at all
        self.assertEqual(self.run_it(good, {f'coco-empty-{i}.jpg': [] for i in range(40)}).stdout, self.run_it(good).stdout)

    def test_unusable_annotations(self):
        good = results('m')
        missing = 'not four numbers'
        outside = 'not inside the picture'
        flat = 'has no area'
        boxes = [(10**400, outside), (-10**400, outside), (float('nan'), outside), (float('inf'), outside), (1.001, outside), (-0.001, outside),
                 (True, missing), (None, missing), ('1', missing), ([], missing), ({}, missing)]
        cases = [([[0.04, 0.27, x, 0.93]], why) for x, why in boxes]
        cases += [([[0.04, 0.27, 0.04, 0.93]], flat), ([[0.04, 0.27, 0.99, 0.27]], flat), ([[0.99, 0.27, 0.04, 0.93]], flat), ([[0.04, 0.93, 0.99, 0.27]], flat),
                  ([[0.99, 0.93, 0.04, 0.27]], flat), ([[0, 0, 1e-200, 1e-200]], flat), ([[0.04, 0.27, 0.99, 0.93], 5], missing), ({'a': 1}, 'not a list'), ('box', 'not a list'), (7, 'not a list'), (False, 'not a list'), ({}, 'not a list')]
        for change, why in cases:
            r = self.run_it(good, {'coco-middle-3.jpg': change})
            self.assertEqual((r.returncode, r.stdout), (1, ''), change)
            for method in ('nearest', 'average'):
                self.assertIn(f'left out m ({method}): no known people in coco-middle-3.jpg', r.stderr)
            self.assertIn(why, r.stderr, change)
            # a photo without people isn't excused
            r = self.run_it(good, {'coco-empty-3.jpg': change})
            self.assertEqual((r.returncode, r.stdout), (1, ''), change)
            self.assertIn('left out m (average): unusable annotation of coco-empty-3.jpg', r.stderr)
        # a hair outside by rounding, whole numbers, and every other one of the right size
        for box in ([0, 0, 1, 1], [-1e-12, 0, 1.0000000000000002, 1]):
            self.assertEqual(self.run_it(good, {'coco-near-3.jpg': [box]}).returncode, 0, box)

    def test_every_unusable_annotation_is_named(self):
        change = {f'coco-far-{i}.jpg': [[0, 0, 10**400, 1]] for i in range(5)}
        # also where the detections of that photo are unusable
        r = self.run_it(results('m').replace('0.800 ', 'x '), change)
        for i in range(5):
            for method in ('nearest', 'average'):
                self.assertRegex(r.stderr, rf'left out m \({method}\):.*no known people in coco-far-{i}\.jpg')

    def test_only_affected_comparisons(self):
        # "other" doesn't look at the photo with the unusable annotation
        other = results('other').replace('coco-far-0.jpg', 'coco-far-zero.jpg')
        truth = {'coco-far-zero.jpg': [[0.04, 0.27, 0.99, 0.93]], 'coco-far-0.jpg': [[0, 0, 10**400, 1]]}
        r = self.run_it(results('m') + other, truth)
        self.assertEqual((r.returncode, r.stdout), (0, self.run_it(other, truth).stdout))
        self.assertIn('left out m (average): no known people in coco-far-0.jpg', r.stderr)
        self.assertNotIn('left out other', r.stderr)

    def test_unreadable(self):
        good = results('m')
        for truth, tsv in [(t, good) for t in (b'', b'{', b'[]', b'null', b'3', b'"x"', b'[' * 100000, b'\xff')] + [(b'{}', b'\xff\n'), (None, good), (b'{}', None)]:
            with tempfile.TemporaryDirectory() as d:
                for name, data in (('truth.json', truth), ('r.tsv', tsv)):
                    if data is not None:
                        with open(f'{d}/{name}', 'wb') as f: f.write(data.encode() if isinstance(data, str) else data)
                r = subprocess.run([sys.executable, f'{HERE}/score_models.py', f'{d}/truth.json', f'{d}/r.tsv'], capture_output=True, text=True)
                self.assertEqual((r.returncode, r.stdout), (1, ''))
                self.assertIn('unusable', r.stderr, (truth and truth[:20], tsv and tsv[:20]))
                self.assertNotIn('Traceback', r.stderr)
        r = subprocess.run([sys.executable, f'{HERE}/score_models.py'], capture_output=True, text=True)
        self.assertEqual(r.returncode, 1)
        self.assertNotIn('Traceback', r.stderr)
        # an integer too long for Python to read by default is just another bad box
        r = self.run_it(good, {}, '{"coco-far-0.jpg": [[0, 0, ' + '9' * 5000 + ', 1]]}')
        self.assertIn('no known people in coco-far-0.jpg (a box is not inside', r.stderr)

    def test_mixed(self):
        r = self.run_it(results('good') + results('bad', counts={'coco-near': 24}))
        self.assertEqual((r.returncode, r.stdout), (0, self.run_it(results('good')).stdout))
        self.assertIn('left out bad (average): 24 of 25 photos "coco-near"', r.stderr)

if __name__ == '__main__': unittest.main()
