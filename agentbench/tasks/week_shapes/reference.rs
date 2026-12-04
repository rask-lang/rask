// SPDX-License-Identifier: (MIT OR Apache-2.0)
const PI: f64 = 3.14159;

enum Shape {
    Circle(f64),
    Rectangle(f64, f64),
    Triangle(f64, f64),
}

impl Shape {
    fn parse(line: &str) -> Shape {
        let mut parts = line.split_whitespace();
        let kind = parts.next().unwrap();
        let mut nums = parts.map(|p| p.parse::<f64>().unwrap());
        match kind {
            "circle" => Shape::Circle(nums.next().unwrap()),
            "rectangle" => Shape::Rectangle(nums.next().unwrap(), nums.next().unwrap()),
            _ => Shape::Triangle(nums.next().unwrap(), nums.next().unwrap()),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Shape::Circle(_) => "circle",
            Shape::Rectangle(..) => "rectangle",
            Shape::Triangle(..) => "triangle",
        }
    }

    fn area(&self) -> f64 {
        match *self {
            Shape::Circle(r) => PI * r * r,
            Shape::Rectangle(w, h) => w * h,
            Shape::Triangle(b, h) => 0.5 * b * h,
        }
    }
}

fn solve(input: &str) -> String {
    let shapes: Vec<Shape> = input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(Shape::parse)
        .collect();

    let mut out: Vec<String> = shapes
        .iter()
        .map(|s| format!("{} {:.2}", s.kind(), s.area()))
        .collect();
    let total = shapes.iter().fold(0.0, |acc, s| acc + s.area());
    out.push(format!("total {total:.2}"));

    let mut largest: Option<&Shape> = None;
    for s in &shapes {
        if largest.map_or(true, |l| s.area() > l.area()) {
            largest = Some(s);
        }
    }
    out.push(format!("largest {}", largest.map_or("none", Shape::kind)));
    out.join("\n")
}
