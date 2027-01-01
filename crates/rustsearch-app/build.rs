#[path = "src/branding.rs"]
mod branding;

fn main() {
    println!("cargo:rerun-if-changed=src/branding.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") { return; }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let icon = out.join("rustsearch.ico");
    let mut bytes = vec![0,0,1,0,3,0];
    let mut images = Vec::new();
    let mut offset = 6 + 3 * 16;
    for size in [16usize, 32, 64] {
        let rgba = branding::rgba(size);
        let stride = ((size + 31) / 32) * 4;
        let mut dib = Vec::new();
        for v in [40u32, size as u32, (size*2) as u32] { dib.extend(v.to_le_bytes()); }
        dib.extend(1u16.to_le_bytes());
        dib.extend(32u16.to_le_bytes());
        for v in [0u32, (size*size*4) as u32, 0,0,0,0] { dib.extend(v.to_le_bytes()); }
        for y in (0..size).rev() {
            for x in 0..size {
                let i = (y*size+x)*4;
                dib.extend([rgba[i+2],rgba[i+1],rgba[i],rgba[i+3]]);
            }
        }
        for y in (0..size).rev() {
            let mut mask = vec![0u8; stride];
            for x in 0..size {
                if rgba[(y*size+x)*4+3] == 0 { mask[x/8] |= 0x80 >> (x%8); }
            }
            dib.extend(mask);
        }
        bytes.extend([size as u8,size as u8,0,0]);
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(32u16.to_le_bytes());
        bytes.extend((dib.len() as u32).to_le_bytes());
        bytes.extend((offset as u32).to_le_bytes());
        offset += dib.len();
        images.push(dib);
    }
    for image in images { bytes.extend(image); }
    std::fs::write(&icon, bytes).expect("write Windows icon");
    winresource::WindowsResource::new()
        .set_icon(icon.to_str().expect("Unicode icon path"))
        .set("ProductName", "RustSearch")
        .set("FileDescription", "Native NTFS File Search")
        .set("CompanyName", "roxas458")
        .set("InternalName", "RustSearch")
        .set("OriginalFilename", "rustsearch.exe")
        .set("FileVersion", "0.1.0")
        .set("ProductVersion", "0.1.0")
        .compile().expect("compile Windows resources");
}
