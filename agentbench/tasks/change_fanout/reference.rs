// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{scope, sleep};
use std::time::Duration;

const WORKERS: usize = 8;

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

/// Eight scoped workers take the next unclaimed job and send back its position
/// with the result; sorting by position restores the input order.
fn solve(input: &str) -> String {
    let jobs = parse(input);
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, String)>();
    scope(|s| {
        for _ in 0..WORKERS {
            let tx = tx.clone();
            let (jobs, next) = (&jobs, &next);
            s.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(i) else {
                    break;
                };
                tx.send((i, slow(job))).unwrap();
            });
        }
    });
    drop(tx);
    let mut results: Vec<(usize, String)> = rx.iter().collect();
    results.sort_by_key(|(i, _)| *i);
    let out: Vec<String> = results.into_iter().map(|(_, r)| r).collect();
    out.join("\n")
}
