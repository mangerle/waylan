//! 音节格预编辑动态规划分词格式化模块

use super::lattice::SyllableLattice;
use super::lattice_types::EdgeKind;

#[derive(Clone, Copy)]
enum PreeditStep {
    SkipSep { prev: usize },
    Edge { prev: usize, edge_idx: usize },
    RawFallback { prev: usize, end: usize },
}

impl SyllableLattice {
    /// 提取从位置 0 出发的最优无容错（或低代价）格式化音节序列
    pub fn best_formatted_preedit(&self) -> String {
        if self.len == 0 {
            return String::new();
        }

        let mut dp_cost = vec![u32::MAX; self.len + 1];
        let mut dp_prev: Vec<Option<PreeditStep>> = vec![None; self.len + 1];
        dp_cost[0] = 0;

        for pos in 0..self.len {
            let cur_cost = dp_cost[pos];
            if cur_cost == u32::MAX {
                continue;
            }
            let next_non_sep = self.skip_separators(pos);
            if next_non_sep > pos {
                if cur_cost < dp_cost[next_non_sep] {
                    dp_cost[next_non_sep] = cur_cost;
                    dp_prev[next_non_sep] = Some(PreeditStep::SkipSep { prev: pos });
                }
                continue;
            }
            for (edge_idx, edge) in self.edges_from[pos].iter().enumerate() {
                if edge.kind == EdgeKind::Fuzzy {
                    continue;
                }
                let penalty = match edge.kind {
                    EdgeKind::Exact => edge.cost,
                    EdgeKind::RuleNormalized => edge.cost + 5,
                    EdgeKind::PartialTail => 25,
                    EdgeKind::Initial => 55,
                    EdgeKind::Typo(_) => edge.cost + 45,
                    EdgeKind::Fuzzy => continue,
                };
                let cand_cost = cur_cost.saturating_add(penalty);
                if cand_cost < dp_cost[edge.end] {
                    dp_cost[edge.end] = cand_cost;
                    dp_prev[edge.end] = Some(PreeditStep::Edge {
                        prev: pos,
                        edge_idx,
                    });
                }
            }
            if self.raw.as_bytes()[pos].is_ascii_lowercase()
                && self.edges_from[pos]
                    .iter()
                    .all(|e| e.kind == EdgeKind::Fuzzy)
            {
                let char_len = self.raw[pos..].chars().next().map_or(1, char::len_utf8);
                let next_pos = (pos + char_len).min(self.len);
                let cand_cost = cur_cost.saturating_add(300);
                if cand_cost < dp_cost[next_pos] {
                    dp_cost[next_pos] = cand_cost;
                    dp_prev[next_pos] = Some(PreeditStep::RawFallback {
                        prev: pos,
                        end: next_pos,
                    });
                }
            }
        }

        if dp_prev[self.len].is_none() {
            return self.raw.clone();
        }

        let mut steps = Vec::with_capacity(self.len / 2 + 2);
        let mut cursor = self.len;
        while cursor > 0 {
            let Some(step) = dp_prev[cursor] else {
                return self.raw.clone();
            };
            steps.push(step);
            cursor = match step {
                PreeditStep::SkipSep { prev }
                | PreeditStep::Edge { prev, .. }
                | PreeditStep::RawFallback { prev, .. } => prev,
            };
        }
        steps.reverse();

        let mut out = String::with_capacity(self.len + steps.len());
        let mut emitted = false;
        let push_part = |out: &mut String, emitted: &mut bool, part: &str| {
            if *emitted {
                out.push('\'');
            }
            out.push_str(part);
            *emitted = true;
        };
        for step in steps {
            match step {
                PreeditStep::SkipSep { .. } => {}
                PreeditStep::RawFallback { prev, end } => {
                    push_part(&mut out, &mut emitted, &self.raw[prev..end]);
                }
                PreeditStep::Edge { prev, edge_idx } => {
                    let edge = &self.edges_from[prev][edge_idx];
                    push_part(&mut out, &mut emitted, &self.raw[edge.start..edge.end]);
                }
            }
        }
        out
    }
}
