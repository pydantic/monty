pub const NUMBER: u8 = increment(0);
pub static ARRAY: [u8; 0] = [];

pub const fn increment(value: u8) -> u8 {
    value + 1
}

pub fn literals(callback: fn(&str, char, char, char)) {
    callback(",)\"", ',', '🦀', '\u{7b}');
}

pub fn control(input: u8, callback: fn() -> String) -> usize {
    let first = callback();
    match input {
        0 => first.len(),
        1 => callback().len(),
        _ => 0,
    }
}
