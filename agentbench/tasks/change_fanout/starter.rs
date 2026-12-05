// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::thread::sleep;
use std::time::Duration;

/// One line of input.
struct Job {
    name: String,
    size: i64,
}

/// Stands in for a remote call: every job takes about 100ms.
fn slow(job: &Job) -> String {
    sleep(Duration::from_millis(100));
    format!("{} {}", job.name, job.size * job.size % 1000)
}

fn parse(input: &str) -> Vec<Job> {
    input
        .lines()
        .filter_map(|line| {
            let w: Vec<&str> = line.split_whitespace().collect();
            let name = w.first()?;
            Some(Job { name: name.to_string(), size: w[1].parse().unwrap() })
        })
        .collect()
}

fn solve(input: &str) -> String {
    let jobs = parse(input);
    let out: Vec<String> = jobs.iter().map(slow).collect();
    out.join("\n")
}
