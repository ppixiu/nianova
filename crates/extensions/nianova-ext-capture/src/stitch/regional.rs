use std::{
    cmp::{Ordering, Reverse},
    collections::HashMap,
    ops::Range,
};

use super::FrameRows;

const BANDS: usize = 12;
const MAX_CANDIDATES: usize = 12;
const MAX_OCCURRENCES: usize = 32;

pub(super) const HISTORY_ROWS: usize = 384;
pub(super) const MAX_REGIONAL_ROWS: usize = 4320;

pub(super) enum Match {
    Shift(isize, u16),
    Ambiguous,
    Weak,
}

fn band_count(width: usize) -> usize {
    (width / 8).clamp(1, BANDS)
}

fn columns(width: usize, band: usize) -> Range<usize> {
    let count = band_count(width);
    4 * (band * width / count)..4 * ((band + 1) * width / count)
}

pub(super) fn fixed_edges(
    old: FrameRows<'_>,
    new: FrameRows<'_>,
    height: usize,
    dy: usize,
    moving: u16,
) -> (usize, usize) {
    let width = old.compare / 4;
    let columns: Vec<_> = (0..band_count(width))
        .filter(|&i| moving & (1 << i) != 0)
        .map(|i| columns(width, i))
        .collect();
    let differences = |a: &[u8], b: &[u8]| {
        columns.iter().fold((0, 0), |(changed, pixels), range| {
            let (d, n) = raw_changes(&a[range.clone()], &b[range.clone()]);
            (changed + d, pixels + n)
        })
    };
    let edge = |bottom: bool| {
        let mut size = 0;
        for inset in 0..(height / 3).min(height - dy) {
            let y = if bottom { height - 1 - inset } else { inset };
            let (stationary, pixels) = differences(old.row(y), new.row(y));
            if stationary > pixels / 100 {
                break;
            }
            let aligned = if bottom {
                differences(old.row(y), new.row(y - dy)).0
            } else {
                differences(old.row(y + dy), new.row(y)).0
            };
            // A stationary row that also fits the scroll may simply be a
            // blank document row. A true border or solid status bar disagrees
            // with the shifted counterpart within the moving columns.
            if aligned >= stationary + (pixels / 48).max(1) {
                size = inset + 1;
            }
        }
        size
    };
    (edge(false), edge(true))
}

pub(super) fn stale_tail(
    old: FrameRows<'_>,
    new: FrameRows<'_>,
    body: Range<usize>,
    dy: usize,
    moving: u16,
) -> bool {
    const TAIL_ROWS: usize = 96;
    const MIN_RUN: usize = 8;
    const MIN_TEXTURE_ROWS: usize = 4;
    let seam = body.end - dy;
    let first = body.start.max(body.end.saturating_sub(TAIL_ROWS));
    let overlap = seam - body.start;
    let width = old.compare / 4;
    let mut stale = 0_u16;
    for i in 0..band_count(width) {
        if moving & (1 << i) == 0 {
            continue;
        }
        let bytes = columns(width, i);
        let before = |y| &old.row(y)[bytes.clone()];
        let after = |y| &new.row(y)[bytes.clone()];
        let suffix = (first..body.end)
            .rev()
            .take_while(|&y| before(y) == after(y))
            .count();
        if suffix >= MIN_RUN {
            let start = body.end - suffix;
            // A copied suffix must contain changing texture and disagree
            // with its previous neighbor one displacement away. Flat and
            // periodic rows cannot establish stale content by equality alone.
            let informative = (start.max(body.start + 1)..body.end)
                .filter(|&y| {
                    let neighbor = if y < seam {
                        y + dy
                    } else if y - body.start >= dy {
                        y - dy
                    } else {
                        return false;
                    };
                    let row = before(y);
                    let (changed, pixels) = raw_changes(row, before(neighbor));
                    changed >= (pixels / 16).max(2)
                        && row != before(y - 1)
                        && describe(row).textured
                })
                .take(MIN_TEXTURE_ROWS)
                .count();
            if informative == MIN_TEXTURE_ROWS {
                stale |= 1 << i;
            }
        }
    }
    if stale == 0 {
        return false;
    }
    // A regional match already identified moving bands. If the fast path
    // supplied all bands, screen out stationary columns only on suspicion.
    let confirmed = if moving == u16::MAX {
        let samples = overlap.min(24);
        let mut confirmed = 0_u16;
        for i in 0..band_count(width) {
            let bytes = columns(width, i);
            let mut motion = 0;
            for sample in 0..samples {
                let y = body.start + (2 * sample + 1) * overlap / (2 * samples);
                let after = &new.row(y)[bytes.clone()];
                let (aligned, pixels) = raw_changes(after, &old.row(y + dy)[bytes.clone()]);
                if aligned <= pixels / 32 {
                    let (stationary, _) = raw_changes(after, &old.row(y)[bytes.clone()]);
                    motion += usize::from(stationary >= (pixels / 16).max(2));
                    if motion == 2 {
                        confirmed |= 1 << i;
                        break;
                    }
                }
            }
        }
        confirmed
    } else {
        moving
    };
    (stale & confirmed).count_ones() * 2 > confirmed.count_ones()
}

pub(super) fn footer_separator(frame: FrameRows<'_>, edge: usize, moving: u16) -> bool {
    let width = frame.compare / 4;
    let mut bordered = 0;
    let mut considered = 0;
    for i in 0..band_count(width) {
        if moving & (1 << i) == 0 {
            continue;
        }
        let bytes = columns(width, i);
        let above = &frame.row(edge - 1)[bytes.clone()];
        let below = &frame.row(edge)[bytes];
        let (changed, count) = raw_changes(above, below);
        considered += 1;
        // A broad, flat color transition is stronger evidence of footer
        // chrome than a boundary inside continuous document texture.
        bordered += usize::from(changed * 3 >= count && !describe(below).textured);
    }
    bordered * 2 > considered
}

#[derive(Clone, Copy)]
struct Row {
    key: u64,
    textured: bool,
}

fn describe(pixels: &[u8]) -> Row {
    let pixels = pixels.as_chunks::<4>().0;
    let step = (pixels.len() / 48).max(1);
    let mut key = 0xcbf2_9ce4_8422_2325_u64;
    let mut textured = false;
    for p in pixels.iter().step_by(step) {
        key = (key ^ u64::from(u32::from_le_bytes(*p))).wrapping_mul(0x100_0000_01b3);
        textured |= rgb_delta(p, &pixels[0]) >= 18;
    }
    Row { key, textured }
}

fn rgb_delta(a: &[u8; 4], b: &[u8; 4]) -> u16 {
    u16::from(a[0].abs_diff(b[0])) + u16::from(a[1].abs_diff(b[1])) + u16::from(a[2].abs_diff(b[2]))
}

struct Band {
    bytes: Range<usize>,
    old: Vec<Row>,
    new: Vec<Row>,
    stationary: Vec<Stationary>,
}

struct Stationary {
    textured: bool,
    changed: usize,
}

struct Search<'a> {
    old: FrameRows<'a>,
    new: FrameRows<'a>,
    // Row in the reference that corresponds to current row 0 at zero shift.
    zero: usize,
    rows: usize,
    first: isize,
    last: isize,
}

impl Search<'_> {
    fn overlap(&self, shift: isize) -> (usize, usize, usize) {
        let start = (self.zero as isize + shift).max(0) as usize;
        let skip = (-(self.zero as isize + shift)).max(0) as usize;
        (
            start,
            skip,
            (self.rows + self.zero - start).min(self.rows - skip),
        )
    }

    fn interior(&self, shift: isize) -> Range<usize> {
        let (old, new, len) = self.overlap(shift);
        // An outer scanline can contain window chrome in either view.
        let skip = usize::from(old == 0 || new == 0);
        new + skip..new + len - 1
    }
}

pub(super) fn find(
    old: FrameRows<'_>,
    last: FrameRows<'_>,
    new: FrameRows<'_>,
    rows: usize,
    zero: usize,
    exact_seed: impl FnOnce() -> Option<isize>,
) -> Match {
    // Short overlaps still have the full-width exact path. Regional evidence
    // needs room for distinct features and for independent pixel checks.
    let min_overlap = (rows / 4).clamp(12, 96);
    if rows <= min_overlap {
        return Match::Weak;
    }
    let reach = (rows - min_overlap) as isize;
    let search = Search {
        old,
        new,
        zero,
        rows,
        first: -reach - zero as isize,
        last: reach,
    };
    let width = new.compare / 4;
    let bands: Vec<_> = (0..band_count(width))
        .map(|i| {
            let bytes = columns(width, i);
            let old: Vec<_> = (0..rows + zero)
                .map(|y| describe(&old.row(y)[bytes.clone()]))
                .collect();
            let (new, stationary) = (0..rows)
                .map(|y| {
                    let before = &last.row(y)[bytes.clone()];
                    let after = &new.row(y)[bytes.clone()];
                    // The saved image may have stationary sidebars from older
                    // viewport positions. Measure zero motion against the live anchor.
                    let live = if zero == 0 || before == &search.old.row(y + zero)[bytes.clone()] {
                        old[y + zero]
                    } else {
                        describe(before)
                    };
                    let same = before == after;
                    (
                        if same { live } else { describe(after) },
                        Stationary {
                            textured: live.textured,
                            changed: if same {
                                0
                            } else {
                                raw_changes(before, after).0
                            },
                        },
                    )
                })
                .unzip();
            Band {
                old,
                new,
                stationary,
                bytes,
            }
        })
        .collect();

    let slots = (search.last - search.first + 1) as usize;
    let mut combined = vec![0_u32; slots];
    let mut local_best = Vec::new();
    for band in &bands {
        let votes = band.votes(&search, slots);
        if let Some((i, _)) = votes
            .iter()
            .enumerate()
            .filter(|&(_, &v)| v >= 4)
            .max_by_key(|&(i, &v)| (v, Reverse((search.first + i as isize).unsigned_abs())))
        {
            local_best.push(i);
        }
        for (total, vote) in combined.iter_mut().zip(votes) {
            // Cap per-band influence so a noisy/repetitive strip cannot crowd out the rest.
            *total += u32::from(vote.min(24));
        }
    }
    let mut ranked: Vec<_> = (0..slots).filter(|&i| combined[i] >= 4).collect();
    ranked.sort_unstable_by_key(|&i| {
        (
            Reverse(combined[i]),
            (search.first + i as isize).unsigned_abs(),
            i,
        )
    });
    ranked.truncate(MAX_CANDIDATES);
    for i in local_best {
        if !ranked.contains(&i) {
            ranked.push(i);
        }
    }

    let mut verified: Vec<_> = ranked
        .into_iter()
        .filter_map(|i| {
            let shift = search.first + i as isize;
            let result = verify(&search, &bands, shift);
            (result.moving != 0).then_some((shift, result))
        })
        .collect();
    if !verified.iter().any(|(_, v)| v.eligible())
        && let Some(shift) = exact_seed()
        && (search.first..=search.last).contains(&shift)
        && !verified.iter().any(|&(other, _)| other == shift)
    {
        verified.push((shift, verify(&search, &bands, shift)));
    }
    verified.sort_unstable_by_key(|&(shift, v)| {
        (
            Reverse(v.eligible()),
            Reverse(v.rank()),
            shift.unsigned_abs(),
            shift,
        )
    });
    let Some(&first) = verified.first().filter(|(_, v)| v.eligible()) else {
        return Match::Weak;
    };
    let Some((shift, best)) = resolve(&search, last, &bands, &verified, first) else {
        return Match::Ambiguous;
    };
    tracing::trace!(
        shift,
        bands = best.moving.count_ones(),
        score = best.score(),
        "long capture verified regional displacement"
    );
    Match::Shift(shift, best.moving)
}

fn resolve(
    search: &Search<'_>,
    last: FrameRows<'_>,
    bands: &[Band],
    candidates: &[(isize, Evidence)],
    first: (isize, Evidence),
) -> Option<(isize, Evidence)> {
    let mut moving_columns = None;
    let mut winner = first;
    // Normally the first pass suffices. If stronger pixel evidence promotes
    // a challenger, it must also explain the remaining competing shifts.
    for _ in 0..2 {
        let (shift, best) = winner;
        let mut unresolved = false;
        let mut local_alias = false;
        let mut support = Vec::new();
        for &(other_shift, other) in candidates {
            if other_shift == shift {
                continue;
            }
            let competing = (other.moving & !best.moving).count_ones();
            let conflict = competing >= 2 && competing * 3 >= best.moving.count_ones();
            let shared = (other.moving & best.moving).count_ones();
            let alias = other.eligible()
                && shared * 3 >= best.moving.count_ones() * 2
                && other.score() + 25 >= best.score();
            if conflict {
                return None;
            }
            if !alias {
                continue;
            }
            let columns = moving_columns
                .get_or_insert_with(|| changed_columns(last, search.new, search.rows));
            support.resize(search.rows, false);
            let (order, local) = compare_shifts(
                search,
                bands,
                columns,
                winner,
                (other_shift, other),
                &mut support,
            );
            tracing::trace!(
                shift,
                other_shift,
                best = best.score(),
                second = other.score(),
                ?order,
                local,
                "long capture compared regional displacements"
            );
            match order {
                Ordering::Greater => {}
                Ordering::Equal if local => local_alias = true,
                Ordering::Equal => unresolved = true,
                Ordering::Less => {
                    winner = (other_shift, other);
                    break;
                }
            }
        }
        if winner.0 == shift {
            if unresolved {
                return None;
            }
            if local_alias {
                let mut features = RowDifferences::default();
                for (y, &supported) in support.iter().enumerate() {
                    if supported {
                        features.add(y);
                    }
                }
                // Multiple clipped views of one marker still count as one
                // location. A clean alias with no contradiction vetoes this
                // path above, even when other rivals exposed distinct ink.
                let columns = moving_columns.as_deref()?;
                if !features.dispersed() || !exact_moving_overlap(search, shift, columns) {
                    return None;
                }
            }
            return Some(winner);
        }
    }
    None
}

fn selected_columns(bands: &[Band], columns: &[u8], mask: u16) -> impl Iterator<Item = usize> {
    bands
        .iter()
        .enumerate()
        .filter(move |(i, _)| mask & (1 << i) != 0)
        .flat_map(|(_, band)| band.bytes.start / 4..band.bytes.end / 4)
        .filter(|&x| columns[x] >= 3)
}

fn exact_moving_overlap(search: &Search<'_>, shift: isize, columns: &[u8]) -> bool {
    search.interior(shift).all(|y| {
        let old_y = (search.zero as isize + shift + y as isize) as usize;
        let (a, b) = (search.new.row(y), search.old.row(old_y));
        a == b || {
            let (a, b) = (a.as_chunks::<4>().0, b.as_chunks::<4>().0);
            a.iter()
                .zip(b)
                .zip(columns)
                .all(|((a, b), &changed)| changed < 3 || a == b)
        }
    })
}

fn changed_columns(last: FrameRows<'_>, new: FrameRows<'_>, rows: usize) -> Vec<u8> {
    let mut changed = vec![0_u8; new.compare / 4];
    for y in 0..rows {
        let (a, b) = (last.row(y), new.row(y));
        if a == b {
            continue;
        }
        for ((p, q), count) in a
            .as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .zip(&mut changed)
        {
            if *count < 3 && rgb_delta(p, q) > 24 {
                *count += 1;
            }
        }
    }
    changed
}

#[derive(Default)]
struct RowDifferences {
    count: usize,
    first: usize,
    last: usize,
    groups: usize,
}

impl RowDifferences {
    fn add(&mut self, y: usize) {
        if self.count == 0 {
            self.first = y;
            self.groups = 1;
        } else if y - self.last >= 5 {
            self.groups += 1;
        }
        self.last = y;
        self.count += 1;
    }

    fn dispersed(&self) -> bool {
        self.count >= 4 && self.groups >= 2 && self.last - self.first >= 16
    }
}

fn compare_shifts(
    search: &Search<'_>,
    bands: &[Band],
    columns: &[u8],
    (a, left): (isize, Evidence),
    (b, right): (isize, Evidence),
    support: &mut [bool],
) -> (Ordering, bool) {
    // Check the union: a candidate must explain moving glyphs in bands it
    // discarded during scoring. Static columns inside a band abstain.
    let selected: Vec<_> = selected_columns(bands, columns, left.moving | right.moving).collect();
    let actual = |y| search.new.row(y).as_chunks::<4>().0;
    let reference = |shift, y| {
        search
            .old
            .row((search.zero as isize + shift + y as isize) as usize)
            .as_chunks::<4>()
            .0
    };
    let errors = |actual: &[[u8; 4]], predicted: &[[u8; 4]]| {
        if actual == predicted {
            return 0;
        }
        selected
            .iter()
            .filter(|&&x| rgb_delta(&actual[x], &predicted[x]) > 24)
            .take(3)
            .count()
    };
    let (area_a, area_b) = (search.interior(a), search.interior(b));
    let common = area_a.start.max(area_b.start)..area_a.end.min(area_b.end);
    let comparable = common.end.saturating_sub(common.start);
    let (mut favors_a, mut favors_b) = (RowDifferences::default(), RowDifferences::default());
    for (y, supported) in support
        .iter_mut()
        .enumerate()
        .take(common.end)
        .skip(common.start)
    {
        let novel = actual(y);
        let (pa, pb) = (reference(a, y), reference(b, y));
        if pa == pb {
            continue;
        }
        let pair = (errors(novel, pa), errors(novel, pb));
        // Include small distinctive strokes in the pooled positions. A rival
        // still needs its own strong contradictions before it can be dismissed.
        *supported |= pair.0 == 0 && pair.1 != 0;
        match pair {
            (0, 3) => favors_a.add(y),
            (3, 0) => favors_b.add(y),
            _ => {}
        }
    }
    match (favors_a.dispersed(), favors_b.dispersed()) {
        (true, false) if favors_a.count >= 2 * favors_b.count => return (Ordering::Greater, false),
        (false, true) if favors_b.count >= 2 * favors_a.count => return (Ordering::Less, false),
        (true, true) => return (Ordering::Equal, false),
        _ if comparable >= 16 => {
            let local = favors_a.count >= 4 && favors_a.groups == 1 && favors_b.count == 0;
            return (Ordering::Equal, local);
        }
        _ => {}
    }
    // Opposite directions can have disjoint overlaps. A clean overlap can
    // defeat dispersed contradictions in the other overlap; extra matching
    // rows alone cannot defeat a periodic candidate with a clean overlap.
    let unexplained = |area: Range<usize>, shift| {
        let mut difference = RowDifferences::default();
        for y in area {
            let (a, b) = (actual(y), reference(shift, y));
            if a != b && errors(a, b) == 3 {
                difference.add(y);
            }
        }
        difference
    };
    let (bad_a, bad_b) = (unexplained(area_a, a), unexplained(area_b, b));
    if bad_a.count <= 2 && bad_b.dispersed() {
        (Ordering::Greater, false)
    } else if bad_b.count <= 2 && bad_a.dispersed() {
        (Ordering::Less, false)
    } else {
        (Ordering::Equal, false)
    }
}

impl Band {
    fn votes(&self, search: &Search<'_>, slots: usize) -> Vec<u16> {
        let mut positions = HashMap::<u64, (usize, usize)>::new();
        let mut prior = vec![0; self.old.len()];
        for (y, previous) in prior
            .iter_mut()
            .enumerate()
            .take(self.old.len() - 1)
            .skip(1)
        {
            if let Some(key) = feature(&self.old, y) {
                let (last, count) = positions.entry(key).or_default();
                *previous = *last;
                *last = y;
                *count += 1;
            }
        }
        let mut votes = vec![0_u16; slots];
        let mut unchanged = 0;
        let mut features = 0;
        for y in 1..self.new.len() - 1 {
            if let Some(key) = feature(&self.new, y) {
                features += 1;
                unchanged += usize::from(self.stationary[y].changed == 0);
                let Some(&(mut old_y, count)) = positions.get(&key) else {
                    continue;
                };
                if count > MAX_OCCURRENCES {
                    continue;
                }
                while old_y != 0 {
                    let shift = old_y as isize - y as isize - search.zero as isize;
                    if shift != 0 && (search.first..=search.last).contains(&shift) {
                        votes[(shift - search.first) as usize] += 1;
                    }
                    old_y = prior[old_y];
                }
            }
        }
        if features > 0
            && unchanged * 10 < features * 9
            && votes.iter().copied().max().unwrap_or(0) < 6
        {
            // Three dispersed blocks per band, with a fixed sample count per
            // offset. This also proposes shifts when exact hashes are unavailable.
            for part in 0..3 {
                let range = (part * search.rows / 3).max(2)
                    ..((part + 1) * search.rows / 3).min(search.rows - 2);
                let Some(y) = range
                    .filter(|&y| feature(&self.new, y).is_some())
                    .min_by_key(|&y| {
                        feature(&self.new, y)
                            .and_then(|key| positions.get(&key))
                            .map_or(0, |&(_, count)| count)
                    })
                else {
                    continue;
                };
                let template = patch(search.new, &self.bytes, y);
                for (i, votes) in votes.iter_mut().enumerate() {
                    let shift = search.first + i as isize;
                    let old_y = y as isize + search.zero as isize + shift;
                    if shift != 0
                        && (2..self.old.len() as isize - 2).contains(&old_y)
                        && self.old[old_y as usize].textured
                        && zncc(&template, &patch(search.old, &self.bytes, old_y as usize)) >= 0.96
                    {
                        *votes += 4;
                    }
                }
            }
        }
        votes
    }
}

fn feature(rows: &[Row], y: usize) -> Option<u64> {
    let (a, b, c) = (rows[y - 1].key, rows[y].key, rows[y + 1].key);
    (rows[y].textured && (a != b || b != c)).then_some(a.rotate_left(19) ^ b ^ c.rotate_right(17))
}

const PATCH_LEN: usize = 5 * 8;

fn patch(frame: FrameRows<'_>, bytes: &Range<usize>, y: usize) -> [i64; PATCH_LEN] {
    let width = bytes.len() / 4;
    std::array::from_fn(|i| {
        let x = bytes.start + 4 * ((2 * (i % 8) + 1) * width / 16);
        let p = &frame.row(y + i / 8 - 2)[x..x + 3];
        (77 * i64::from(p[0]) + 150 * i64::from(p[1]) + 29 * i64::from(p[2])) >> 8
    })
}

fn zncc(a: &[i64; PATCH_LEN], b: &[i64; PATCH_LEN]) -> f64 {
    let (mut sum_a, mut sum_b, mut aa, mut bb, mut ab) = (0, 0, 0, 0, 0);
    for (&a, &b) in a.iter().zip(b) {
        sum_a += a;
        sum_b += b;
        aa += a * a;
        bb += b * b;
        ab += a * b;
    }
    let n = PATCH_LEN as i64;
    let (aa, bb) = (n * aa - sum_a * sum_a, n * bb - sum_b * sum_b);
    // Variance below 4 luma levels squared is indistinguishable from a flat patch.
    if aa < 4 * n * n || bb < 4 * n * n {
        return 0.0;
    }
    (n * ab - sum_a * sum_b) as f64 / (aa as f64 * bb as f64).sqrt()
}

#[derive(Clone, Copy, Default)]
struct Evidence {
    moving: u16,
    fixed: u32,
    unrelated: u32,
    quality: u32,
    rows: usize,
    span: usize,
    min_span: usize,
}

impl Evidence {
    fn eligible(self) -> bool {
        let moving = self.moving.count_ones();
        let span = if self.fixed >= 2 { self.min_span } else { 6 };
        moving != 0
            && moving * 2 > self.fixed
            && moving >= self.unrelated
            && self.rows >= 4
            && self.span >= span
    }

    fn score(self) -> u32 {
        self.quality / self.moving.count_ones().max(1)
    }

    fn rank(self) -> u32 {
        self.score() + 20 * self.moving.count_ones()
    }
}

fn verify(search: &Search<'_>, bands: &[Band], shift: isize) -> Evidence {
    let (a, b, len) = search.overlap(shift);
    let mut evidence = Evidence {
        // A small moving box inside otherwise stable textured content is
        // insufficient even when its own pixels give an exact match.
        min_span: (len / 8).clamp(6, 24),
        ..Evidence::default()
    };
    let (mut first, mut last) = (len, 0);
    for (i, band) in bands.iter().enumerate() {
        let (mut informative, mut flawed, mut fixed, mut baseline, mut moving) = (0, 0, 0, 0, 0);
        let (mut error, mut pixels) = (0, 0);
        let (mut start, mut end) = (len, 0);
        for y in 0..len {
            let old = band.old[a + y];
            let new = band.new[b + y];
            let zero = &band.stationary[b + y];
            if !old.textured && !new.textured && !zero.textured {
                continue;
            }
            let new_row = &search.new.row(b + y)[band.bytes.clone()];
            let old_row = &search.old.row(a + y)[band.bytes.clone()];
            let (different, count) = raw_changes(old_row, new_row);
            let stationary = zero.changed;
            informative += 1;
            error += different;
            pixels += count;
            // Isolated cursor pixels can vary. In small bands even one
            // changed pixel is significant for ranking against a competing shift.
            let aligned = different <= count / 16;
            flawed += usize::from(!aligned);
            baseline += usize::from(new.textured || zero.textured);
            fixed += usize::from(new.textured && zero.textured && stationary <= count / 16);
            if aligned
                && (old.textured || new.textured)
                && stationary >= different + (count / 32).max(1)
            {
                start = start.min(y);
                end = y;
                moving += 1;
            }
        }
        // A bounded share of textured rows may contain a caret, a highlight,
        // or an edge. Empty background never dilutes those mismatches.
        if moving >= 3 && flawed <= (informative / 5).max(1) {
            evidence.moving |= 1 << i;
            evidence.quality += (1000 - flawed * 650 / informative - error * 350 / pixels) as u32;
            evidence.rows = evidence.rows.max(moving);
            first = first.min(start);
            last = last.max(end);
        } else if fixed >= 4 && fixed * 4 >= baseline * 3 {
            evidence.fixed += 1;
        } else if flawed >= len.div_ceil(3) {
            evidence.unrelated += 1;
        }
    }
    evidence.span = last.saturating_sub(first);
    evidence
}

fn raw_changes(a: &[u8], b: &[u8]) -> (usize, usize) {
    let stride = (a.len() / 4 / 64).max(1);
    let count = (a.len() / 4).div_ceil(stride);
    if a == b {
        return (0, count);
    }
    let different = a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .step_by(stride)
        .filter(|(p, q)| rgb_delta(p, q) > 12)
        .count();
    (different, count)
}
