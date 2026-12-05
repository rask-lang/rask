// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

const STEP_LIMIT: usize = 100_000;

fn is_integer(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn solve(input: &str) -> String {
    let program: Vec<Vec<&str>> = input.split('\n').map(|l| l.split_whitespace().collect()).collect();

    let mut regs: HashMap<&str, i64> = HashMap::new();
    let mut out: Vec<String> = Vec::new();
    let mut pc: i64 = 0;
    let mut steps = 0;
    while pc >= 0 && (pc as usize) < program.len() {
        steps += 1;
        if steps > STEP_LIMIT {
            out.push("error: step limit".to_string());
            break;
        }
        let ins = &program[pc as usize];
        let Some(&op) = ins.first() else {
            pc += 1;
            continue;
        };
        if op.starts_with(';') {
            pc += 1;
            continue;
        }
        let value = |x: &str| -> i64 {
            if is_integer(x) {
                x.parse().unwrap()
            } else {
                regs.get(x).copied().unwrap_or(0)
            }
        };
        match op {
            "set" => {
                let v = value(ins[2]);
                regs.insert(ins[1], v);
            }
            "add" | "sub" | "mul" => {
                let (current, v) = (regs.get(ins[1]).copied().unwrap_or(0), value(ins[2]));
                let result = match op {
                    "add" => current + v,
                    "sub" => current - v,
                    _ => current * v,
                };
                regs.insert(ins[1], result);
            }
            "div" => {
                let d = value(ins[2]);
                if d == 0 {
                    out.push(format!("error: division by zero at line {}", pc + 1));
                    break;
                }
                let current = regs.get(ins[1]).copied().unwrap_or(0);
                regs.insert(ins[1], current / d);
            }
            "jnz" => {
                if value(ins[1]) != 0 {
                    pc += value(ins[2]);
                    continue;
                }
            }
            "print" => out.push(value(ins[1]).to_string()),
            _ => {
                out.push(format!("error: unknown instruction at line {}", pc + 1));
                break;
            }
        }
        pc += 1;
    }
    out.join("\n")
}
