// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct State {
    row: usize,
    col: usize,
    keys: u8, // bit k is set once key 'a'+k is held
}

fn solve(input: &str) -> String {
    let rows: Vec<&[u8]> = input.split('\n').filter(|l| !l.is_empty()).map(str::as_bytes).collect();
    let height = rows.len();
    let width = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    // Cells past the end of a short row are walls.
    let at = |r: usize, c: usize| rows[r].get(c).copied().unwrap_or(b'#');

    let mut start = State { row: 0, col: 0, keys: 0 };
    for (r, row) in rows.iter().enumerate() {
        if let Some(c) = row.iter().position(|&b| b == b'S') {
            start = State { row: r, col: c, keys: 0 };
        }
    }

    let mut dist: HashMap<State, usize> = HashMap::from([(start, 0)]);
    let mut queue = VecDeque::from([start]);
    while let Some(cur) = queue.pop_front() {
        if at(cur.row, cur.col) == b'E' {
            return dist[&cur].to_string();
        }
        for (dr, dc) in [(1i32, 0i32), (-1, 0), (0, 1), (0, -1)] {
            let r = cur.row as i32 + dr;
            let c = cur.col as i32 + dc;
            if r < 0 || c < 0 || r as usize >= height || c as usize >= width {
                continue;
            }
            let (r, c) = (r as usize, c as usize);
            let cell = at(r, c);
            let mut keys = cur.keys;
            match cell {
                b'#' => continue,
                b'A'..=b'F' if keys & (1 << (cell - b'A')) == 0 => continue,
                b'a'..=b'f' => keys |= 1 << (cell - b'a'),
                _ => {}
            }
            let next = State { row: r, col: c, keys };
            if !dist.contains_key(&next) {
                dist.insert(next, dist[&cur] + 1);
                queue.push_back(next);
            }
        }
    }
    "-1".to_string()
}
