#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDomain {
    pub minimum: i64,
    pub maximum: i64,
    pub interesting: Vec<i64>,
}

impl InputDomain {
    pub fn bounded(minimum: i64, maximum: i64) -> Self {
        Self {
            minimum,
            maximum,
            interesting: vec![minimum, -1, 0, 1, maximum],
        }
    }
    pub fn values(&self) -> Vec<i64> {
        let mut values = self
            .interesting
            .iter()
            .copied()
            .filter(|value| self.minimum <= *value && *value <= self.maximum)
            .collect::<Vec<_>>();
        values.sort();
        values.dedup();
        values
    }
}

#[derive(Clone, Debug)]
pub struct InputGenerator {
    domains: Vec<InputDomain>,
    cursor: Vec<usize>,
    values: Vec<Vec<i64>>,
    done: bool,
}

impl InputGenerator {
    pub fn new(domains: Vec<InputDomain>) -> Self {
        let values = domains.iter().map(InputDomain::values).collect::<Vec<_>>();
        let done = values.iter().any(Vec::is_empty);
        let cursor = vec![0; values.len()];
        Self {
            domains,
            cursor,
            values,
            done,
        }
    }
    pub fn domains(&self) -> &[InputDomain] {
        &self.domains
    }
}

impl Iterator for InputGenerator {
    type Item = Vec<i64>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let current = self
            .cursor
            .iter()
            .enumerate()
            .map(|(index, cursor)| self.values[index][*cursor])
            .collect();
        if self.cursor.is_empty() {
            self.done = true;
            return Some(current);
        }
        for index in (0..self.cursor.len()).rev() {
            self.cursor[index] += 1;
            if self.cursor[index] < self.values[index].len() {
                break;
            }
            self.cursor[index] = 0;
            if index == 0 {
                self.done = true;
            }
        }
        Some(current)
    }
}
