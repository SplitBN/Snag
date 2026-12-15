// Draws the icon: viewfinder corners around a dot. Shared with build.rs, so std only.

/// Returns BGRA pixels, top row first.
pub fn draw(size: usize, dot: [u8; 3], frame: [u8; 3], tile: bool) -> Vec<u8> {
    let mut out = vec![0u8; size * size * 4];
    const N: usize = 4;
    for y in 0..size {
        for x in 0..size {
            let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
            for s in 0..N * N {
                let u = (x as f32 + ((s % N) as f32 + 0.5) / N as f32) / size as f32 - 0.5;
                let v = (y as f32 + ((s / N) as f32 + 0.5) / N as f32) / size as f32 - 0.5;
                if let Some(c) = at(u, v, dot, frame, tile) {
                    r += c[0] as f32;
                    g += c[1] as f32;
                    b += c[2] as f32;
                    a += 1.0;
                }
            }
            if a > 0.0 {
                let i = (y * size + x) * 4;
                out[i] = (b / a) as u8;
                out[i + 1] = (g / a) as u8;
                out[i + 2] = (r / a) as u8;
                out[i + 3] = (a * 255.0 / (N * N) as f32) as u8;
            }
        }
    }
    out
}

fn at(u: f32, v: f32, dot: [u8; 3], frame: [u8; 3], tile: bool) -> Option<[u8; 3]> {
    let k = if tile { 0.66 } else { 0.96 };
    let (x, y) = (u.abs() / k, v.abs() / k);
    if (x * x + y * y).sqrt() < 0.2 {
        return Some(dot);
    }
    // Rounded square outline, with the middle of each side cut away.
    let round = |half: f32, rad: f32, x: f32, y: f32| {
        let (dx, dy) = ((x - half + rad).max(0.0), (y - half + rad).max(0.0));
        x <= half && y <= half && (dx * dx + dy * dy).sqrt() <= rad
    };
    if round(0.5, 0.18, x, y) && !round(0.375, 0.07, x, y) && x > 0.17 && y > 0.17 {
        return Some(frame);
    }
    (tile && round(0.5, 0.11, u.abs(), v.abs())).then_some([24, 25, 28])
}
