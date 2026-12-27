/// Shared application and tray artwork, rendered without external assets.
pub fn rgba(size: usize) -> Vec<u8> {
    let mut pixels = vec![0; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let px = (x as f32 + 0.5) / size as f32;
            let py = (y as f32 + 0.5) / size as f32;
            let dx = px - 0.5;
            let dy = py - 0.5;
            let background = dx.abs().max(dy.abs()) < 0.46 && (dx.abs()-0.34).max(0.0).hypot((dy.abs()-0.34).max(0.0)) < 0.12;
            let radius = (px-0.42).hypot(py-0.42);
            let ring = radius > 0.16 && radius < 0.24;
            let t = ((px+py-1.10)/2.0).clamp(0.0,0.22);
            let handle = (px-0.55-t).hypot(py-0.55-t) < 0.055;
            let color = if ring || handle { [255,255,255,255] } else if background { [24,92,168,255] } else { [0,0,0,0] };
            pixels[(y*size+x)*4..(y*size+x)*4+4].copy_from_slice(&color);
        }
    }
    pixels
}
