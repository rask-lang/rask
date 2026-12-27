// SPDX-License-Identifier: (MIT OR Apache-2.0)

#[no_mangle]
pub extern "C" fn rust_mix(a: i64, b: i64) -> i64 {
    let v = vec![a, b];
    v.iter().sum::<i64>() * 3
}
