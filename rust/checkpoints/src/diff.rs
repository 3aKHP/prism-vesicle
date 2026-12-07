use crate::file_history::FileCheckpointDiffStats;

#[derive(Default)]
pub(crate) struct DiffAccumulator {
    pub stats: FileCheckpointDiffStats,
}

impl DiffAccumulator {
    pub fn add(&mut self, path: &str, old: Option<&[u8]>, new: Option<&[u8]>) {
        self.stats.files_changed.push(path.into());
        let old = String::from_utf8_lossy(old.unwrap_or_default());
        let new = String::from_utf8_lossy(new.unwrap_or_default());
        let deleted = old.split_inclusive('\n').collect::<Vec<_>>();
        let inserted = new.split_inclusive('\n').collect::<Vec<_>>();
        let common = common_lines(&deleted, &inserted);
        self.stats.insertions += inserted.len() - common;
        self.stats.deletions += deleted.len() - common;
    }
}

/// Myers shortest edit distance, as in diffLines. Only the number of equal
/// lines is needed, so retain the current frontier, not the edit script.
fn common_lines(left: &[&str], right: &[&str]) -> usize {
    let prefix = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let left = &left[prefix..];
    let right = &right[prefix..];
    let suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let left = &left[..left.len() - suffix];
    let right = &right[..right.len() - suffix];
    if left.is_empty() || right.is_empty() {
        return prefix + suffix;
    }
    // Lines unique to one side cannot contribute to a common subsequence.
    // Removing them avoids a quadratic edit search for unrelated files.
    let left_set: std::collections::HashSet<_> = left.iter().copied().collect();
    let right_set: std::collections::HashSet<_> = right.iter().copied().collect();
    let left: Vec<_> = left
        .iter()
        .filter(|line| right_set.contains(**line))
        .collect();
    let right: Vec<_> = right
        .iter()
        .filter(|line| left_set.contains(**line))
        .collect();

    let n = left.len() as isize;
    let m = right.len() as isize;
    let offset = n + m + 1;
    let mut frontier = vec![0; (2 * offset + 1) as usize];
    for distance in 0..=n + m {
        for diagonal in (-distance..=distance).step_by(2) {
            let index = (offset + diagonal) as usize;
            let mut x = if diagonal == -distance
                || (diagonal != distance && frontier[index - 1] < frontier[index + 1])
            {
                frontier[index + 1]
            } else {
                frontier[index - 1] + 1
            };
            let mut y = x - diagonal;
            while x < n && y < m && left[x as usize] == right[y as usize] {
                x += 1;
                y += 1;
            }
            frontier[index] = x;
            if x >= n && y >= m {
                return prefix + suffix + ((n + m - distance) / 2) as usize;
            }
        }
    }
    unreachable!("deleting and inserting every line always yields a diff")
}
