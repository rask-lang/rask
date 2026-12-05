// SPDX-License-Identifier: (MIT OR Apache-2.0)
const ALL_DIGITS: u32 = 0x3FE; // bits 1 through 9

/// Tracks which digits each row, column and box already holds, so the
/// candidates for a cell are three mask lookups.
struct Board {
    cells: [u8; 81],
    rows: [u32; 9],
    cols: [u32; 9],
    boxes: [u32; 9],
}

fn box_of(i: usize) -> usize {
    i / 27 * 3 + i % 9 / 3
}

impl Board {
    fn candidates(&self, i: usize) -> u32 {
        ALL_DIGITS & !(self.rows[i / 9] | self.cols[i % 9] | self.boxes[box_of(i)])
    }

    fn place(&mut self, i: usize, d: u8) {
        self.cells[i] = d;
        self.rows[i / 9] |= 1 << d;
        self.cols[i % 9] |= 1 << d;
        self.boxes[box_of(i)] |= 1 << d;
    }

    fn clear(&mut self, i: usize) {
        let d = self.cells[i];
        self.cells[i] = 0;
        self.rows[i / 9] &= !(1 << d);
        self.cols[i % 9] &= !(1 << d);
        self.boxes[box_of(i)] &= !(1 << d);
    }

    /// Always branches on the empty cell with the fewest candidates.
    fn fill(&mut self) -> bool {
        let mut best: Option<(usize, u32)> = None;
        for i in (0..81).filter(|&i| self.cells[i] == 0) {
            let mask = self.candidates(i);
            if best.map_or(true, |(_, m)| mask.count_ones() < m.count_ones()) {
                best = Some((i, mask));
            }
        }
        let Some((i, mask)) = best else {
            return true;
        };
        for d in (1..=9u8).filter(|&d| mask & (1 << d) != 0) {
            self.place(i, d);
            if self.fill() {
                return true;
            }
            self.clear(i);
        }
        false
    }
}

fn solve(input: &str) -> String {
    let rows: Vec<&[u8]> = input
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::as_bytes)
        .collect();

    let mut board = Board { cells: [0; 81], rows: [0; 9], cols: [0; 9], boxes: [0; 9] };
    for i in 0..81 {
        let c = rows[i / 9][i % 9];
        if c == b'.' {
            continue;
        }
        let d = c - b'0';
        if board.candidates(i) & (1 << d) == 0 {
            return "no solution".to_string(); // the givens already clash
        }
        board.place(i, d);
    }
    if !board.fill() {
        return "no solution".to_string();
    }

    board
        .cells
        .chunks(9)
        .map(|row| row.iter().map(|d| (b'0' + d) as char).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}
