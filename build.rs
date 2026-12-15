#[path = "src/icon.rs"]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let sizes = [16usize, 24, 32, 48, 64, 128, 256];
    let mut head = vec![0u8, 0, 1, 0, sizes.len() as u8, 0];
    let mut body = vec![];
    for s in sizes {
        let px = icon::draw(s, [255, 201, 60], [240, 240, 236], true);
        let mut img = vec![];
        for v in [40u32, s as u32, s as u32 * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            img.extend(v.to_le_bytes())
        }
        for row in px.chunks(s * 4).rev() {
            img.extend_from_slice(row)
        }
        img.resize(img.len() + s.div_ceil(32) * 4 * s, 0);
        head.extend([s as u8, s as u8, 0, 0, 1, 0, 32, 0]);
        head.extend((img.len() as u32).to_le_bytes());
        head.extend(((6 + 16 * sizes.len() + body.len()) as u32).to_le_bytes());
        body.extend(img);
    }
    head.extend(body);
    let ico = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("snag.ico");
    std::fs::write(&ico, head).unwrap();
    let mut r = winresource::WindowsResource::new();
    r.set_icon(ico.to_str().unwrap());
    r.set("ProductName", "Snag").set("FileDescription", "Snag");
    r.compile().unwrap();
}
