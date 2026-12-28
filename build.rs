use std::path::Path;

const SIZES: [usize; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn segment(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    ((x - ax - t * dx).powi(2) + (y - ay - t * dy).powi(2)).sqrt()
}

fn sample(x: f32, y: f32) -> Option<[f32; 3]> {
    let corner = 0.22;
    let (cx, cy) = (x.clamp(corner, 1.0 - corner), y.clamp(corner, 1.0 - corner));
    if (x - cx).powi(2) + (y - cy).powi(2) > corner * corner {
        return None;
    }
    let white = [244.0, 250.0, 249.0];
    let (from_x, from_y) = (x - 0.5, y - 0.36);
    let radius = (from_x * from_x + from_y * from_y).sqrt();
    if (x - 0.5).powi(2) + (y - 0.52).powi(2) < 0.095 * 0.095 {
        return Some([255.0, 196.0, 92.0]);
    }
    let rim = segment(x, y, 0.15, 0.36, 0.85, 0.36) < 0.05;
    let bowl = from_y >= 0.0 && (radius - 0.34).abs() < 0.042;
    let inside = from_y > 0.0 && radius < 0.34;
    let mesh = inside
        && [-0.17f32, 0.0, 0.17]
            .iter()
            .any(|shift| (from_x - from_y - shift).abs() < 0.022 || (from_x + from_y - shift).abs() < 0.022);
    if rim || bowl || mesh {
        return Some(white);
    }
    Some([38.0 - 20.0 * y, 186.0 - 62.0 * y, 170.0 - 40.0 * y])
}

fn image(size: usize) -> Vec<u8> {
    const GRID: usize = 4;
    let mut out = Vec::new();
    for number in [40, size as u32, size as u32 * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
        out.extend(number.to_le_bytes());
    }
    for row in (0..size).rev() {
        for column in 0..size {
            let mut sum = [0.0f32; 3];
            let mut covered = 0;
            for at in 0..GRID * GRID {
                let place = |pixel: usize, part: usize| (pixel as f32 + (part as f32 + 0.5) / GRID as f32) / size as f32;
                if let Some(rgb) = sample(place(column, at % GRID), place(row, at / GRID)) {
                    (0..3).for_each(|i| sum[i] += rgb[i]);
                    covered += 1;
                }
            }
            let [r, g, b] = sum.map(|channel| (channel / covered.max(1) as f32) as u8);
            out.extend([b, g, r, (covered * 255 / (GRID * GRID)) as u8]);
        }
    }
    out.resize(out.len() + size.div_ceil(32) * 4 * size, 0);
    out
}

fn resource(kind: u16, name: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    [data.len() as u32, 32].iter().for_each(|number| out.extend(number.to_le_bytes()));
    [0xFFFF, kind, 0xFFFF, name].iter().for_each(|number| out.extend(number.to_le_bytes()));
    out.resize(32, 0);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

fn logo() -> Vec<u8> {
    let mut out = resource(0, 0, &[]);
    let mut group: Vec<u8> = [0, 1, SIZES.len() as u16].into_iter().flat_map(u16::to_le_bytes).collect();
    for (id, size) in (1..).zip(SIZES) {
        let image = image(size);
        // 256 is written as 0.
        group.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(u16::to_le_bytes(id));
        out.extend(resource(RT_ICON, id, &image));
    }
    out.extend(resource(RT_GROUP_ICON, 1, &group));
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let file = Path::new(&std::env::var("OUT_DIR").unwrap()).join("logo.res");
        std::fs::write(&file, logo()).unwrap();
        println!("cargo:rustc-link-arg-bins={}", file.display());
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
        println!("cargo:rustc-link-arg-bin=trawl-gui=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=trawl-gui=/MANIFESTDEPENDENCY:type='win32' \
name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' \
publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
