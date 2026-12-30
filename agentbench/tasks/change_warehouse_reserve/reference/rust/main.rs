// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Runs a warehouse script: one command per line, output lines in order.

mod model;
mod orders;
mod parse;
mod report;
mod stock;

use model::Warehouse;
use parse::{parse, Command};
use stock::Outcome;

fn run(w: &mut Warehouse, command: Command, out: &mut Vec<String>) -> Outcome {
    match command {
        Command::NewItem { sku, weight, kind } => w.add_item(&sku, weight, &kind),
        Command::NewBin { id, zone, kind, cap } => w.add_bin(&id, &zone, &kind, cap),
        Command::Receive { sku, qty, bin } => w.receive(&sku, qty, &bin, out),
        Command::Move { sku, qty, from, to } => w.move_units(&sku, qty, &from, &to),
        Command::Count { bin, sku, qty } => w.count(&bin, &sku, qty, out),
        Command::Place { id, lines } => w.place(&id, lines, out),
        Command::Ship { id } => w.ship(&id, out),
        Command::Cancel { id } => w.cancel(&id, out),
        Command::Stock { sku } => w.stock(&sku, out),
        Command::Bins { zone } => Ok(w.list_bins(zone.as_deref(), out)),
        Command::Orders => Ok(w.list_orders(out)),
        Command::Low { threshold } => Ok(w.low(threshold, out)),
        Command::History { sku } => w.show_history(&sku, out),
        Command::Zones => Ok(w.zones(out)),
        Command::BadArguments { name } => Err(format!("error: bad arguments to {name}")),
        Command::Unknown { name } => Err(format!("error: unknown command {name}")),
    }
}

fn solve(input: &str) -> String {
    let mut w = Warehouse::new();
    let mut out = Vec::new();
    for line in input.lines() {
        let Some(command) = parse(line) else { continue };
        if let Err(err) = run(&mut w, command, &mut out) {
            out.push(err);
        }
    }
    out.join("\n")
}
