// SPDX-License-Identifier: (MIT OR Apache-2.0)
fn step(grid: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let alive_at = |i: i32, j: i32| {
        i >= 0
            && j >= 0
            && grid.get(i as usize).and_then(|row| row.get(j as usize)) == Some(&b'#')
    };
    (0..grid.len())
        .map(|i| {
            (0..grid[i].len())
                .map(|j| {
                    let (i, j) = (i as i32, j as i32);
                    let neighbours = (-1..=1)
                        .flat_map(|di| (-1..=1).map(move |dj| (di, dj)))
                        .filter(|&d| d != (0, 0))
                        .filter(|&(di, dj)| alive_at(i + di, j + dj))
                        .count();
                    if neighbours == 3 || (neighbours == 2 && alive_at(i, j)) {
                        b'#'
                    } else {
                        b'.'
                    }
                })
                .collect()
        })
        .collect()
}

fn solve(input: &str) -> String {
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let generations: usize = first.trim().parse().unwrap();
    let mut grid: Vec<Vec<u8>> = rest
        .split('\n')
        .filter(|l| !l.is_empty())
        .map(|l| l.as_bytes().to_vec())
        .collect();
    for _ in 0..generations {
        grid = step(&grid);
    }
    grid.iter()
        .map(|row| String::from_utf8_lossy(row).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}
