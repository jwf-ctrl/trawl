pub const READONLY: u16 = 0x1;
pub const HIDDEN: u16 = 0x2;
pub const SYSTEM: u16 = 0x4;
pub const EXTRA_LINK: u16 = 0x8;
pub const DIR: u16 = 0x10;
pub const REPARSE: u16 = 0x400;

pub const LETTERS: [(char, u16); 13] = [
    ('r', READONLY),
    ('h', HIDDEN),
    ('s', SYSTEM),
    ('d', DIR),
    ('a', 0x20),
    ('n', 0x80),
    ('t', 0x100),
    ('p', 0x200),
    ('l', REPARSE),
    ('c', 0x800),
    ('o', 0x1000),
    ('i', 0x2000),
    ('e', 0x4000),
];

pub fn from_windows(attributes: u32) -> u16 {
    attributes as u16 & 0x7FBF & !EXTRA_LINK
}

pub fn letters(attributes: u16) -> String {
    LETTERS.iter().filter(|(_, bit)| attributes & bit != 0).map(|(letter, _)| letter.to_ascii_uppercase()).collect()
}
