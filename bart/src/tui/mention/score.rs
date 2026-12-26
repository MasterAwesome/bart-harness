use fuzzy_matcher::{
    FuzzyMatcher,
    skim::{SkimMatcherV2, SkimScoreConfig},
};

pub(super) struct Scorer<'a> {
    query: &'a str,
    skim: SkimMatcherV2,
    sparse: Option<Sparse>,
}

impl<'a> Scorer<'a> {
    pub(super) fn new(query: &'a str) -> Self {
        Self {
            query,
            skim: SkimMatcherV2::default().ignore_case(),
            sparse: Sparse::new(query.as_bytes()),
        }
    }

    pub(super) fn score(&mut self, text: &str) -> Option<i64> {
        match &mut self.sparse {
            Some(sparse) if text.is_ascii() => sparse
                .score(self.query.as_bytes(), text.as_bytes())
                .map(i64::from),
            _ => self.skim.fuzzy_match(text, self.query),
        }
    }

    pub(super) fn indices(&self, text: &str) -> Vec<usize> {
        self.skim
            .fuzzy_indices(text, self.query)
            .map_or_else(Vec::new, |(_, at)| at)
    }
}

#[derive(Clone, Copy, Default)]
struct Row {
    end: i32,
    score: i32,
    gap: i32,
}

impl Row {
    fn extend(self, pos: i32, bonus: i32, config: SkimScoreConfig) -> i32 {
        let skip = self.gap_at(pos - 1, config) + bonus;
        if self.end + 1 == pos {
            skip.max(self.score + bonus.max(config.bonus_consecutive))
        } else {
            skip
        }
    }

    fn gap_at(self, pos: i32, config: SkimScoreConfig) -> i32 {
        self.gap + (pos - self.end) * config.gap_extension
    }
}

struct Sparse {
    positions: [u64; 128],
    rows: Vec<Row>,
}

impl Sparse {
    fn new(query: &[u8]) -> Option<Self> {
        if query.len() > 64
            || !query.is_ascii()
            || query.windows(2).any(|w| w[0].eq_ignore_ascii_case(&w[1]))
        {
            return None;
        }
        let mut positions = [0; 128];
        for (i, &ch) in query.iter().enumerate() {
            positions[usize::from(ch.to_ascii_lowercase())] |= 1 << i;
            positions[usize::from(ch.to_ascii_uppercase())] |= 1 << i;
        }
        Some(Self {
            positions,
            rows: vec![Row::default(); query.len()],
        })
    }

    fn score(&mut self, query: &[u8], text: &[u8]) -> Option<i32> {
        let config = SkimScoreConfig::default();
        let mut matched = 0;
        let mut reachable = 1_u64;
        let mut best = i32::MIN;
        let mut prev = 0;
        for (pos, &ch) in (0_i32..).zip(text) {
            let mut mask = self.positions[usize::from(ch)] & reachable;
            if mask == 0 {
                prev = ch;
                continue;
            }
            let bonus = boundary_bonus(prev, ch, config);
            prev = ch;
            while mask != 0 {
                let i = mask.ilog2() as usize;
                mask ^= 1 << i;
                let mut score = config.score_match;
                if ch != query[i] {
                    score += config.penalty_case_mismatch;
                }
                score += if i == 0 {
                    bonus + config.gap_extension
                } else {
                    self.rows[i - 1].extend(pos, bonus, config)
                };
                let gap = if i == matched {
                    matched += 1;
                    reachable = (reachable << 1) | 1;
                    match i {
                        0 => i32::MIN,
                        1 => 2 * config.gap_extension,
                        _ => {
                            let reused = self.rows[i - 2];
                            if i + 1 == query.len() && reused.end + 1 == pos {
                                best = reused.score;
                            }
                            reused.gap_at(pos, config)
                        }
                    }
                } else {
                    self.rows[i].gap_at(pos, config)
                };
                self.rows[i] = Row {
                    end: pos,
                    score,
                    gap: gap.max(score + config.gap_start),
                };
                if i + 1 == query.len() {
                    best = best.max(score);
                }
            }
        }
        (matched == query.len()).then_some(best)
    }
}

fn boundary_bonus(prev: u8, ch: u8, config: SkimScoreConfig) -> i32 {
    match prev {
        0 => config.bonus_head * config.bonus_first_char_multiplier,
        b' ' | b'/' | b'\\' | b'|' | b'(' | b')' | b'[' | b']' | b'{' | b'}' => config.bonus_head,
        b'!'..=b'\'' | b'*'..=b'.' | b':'..=b'@' | b'^'..=b'`' | b'~' => config.bonus_break,
        _ if !prev.is_ascii_uppercase() && ch.is_ascii_uppercase() => config.bonus_camel,
        _ => 0,
    }
}
