//! Ícone do servidor (`server-icon.png`, 64×64): é a imagem que aparece na
//! lista de Multijogador. O navegador já manda redimensionado.

const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// O Minecraft ignora ícones maiores que isso na prática (64×64 PNG fica bem abaixo).
const MAX_BYTES: usize = 64 * 1024;

pub fn encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = c.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() { ABC[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in text.trim_end_matches('=').bytes() {
        acc = (acc << 6) | ABC.iter().position(|x| *x == c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// PNG de verdade e exatamente 64×64 (senão o Minecraft se recusa a carregar).
pub fn valid(png: &[u8]) -> bool {
    png.len() <= MAX_BYTES
        && png.starts_with(b"\x89PNG\r\n\x1a\n")
        && png.get(12..24) == Some(b"IHDR\0\0\0\x40\0\0\0\x40")
}

pub fn path(server_dir: &str) -> String {
    crate::jsutil::path_join(&[server_dir, "server-icon.png"])
}

/// `data:image/png;base64,…` do ícone atual, se houver um válido.
pub fn data_url(server_dir: &str) -> Option<String> {
    let png = std::fs::read(path(server_dir)).ok().filter(|p| valid(p))?;
    Some(format!("data:image/png;base64,{}", encode(&png)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_ida_e_volta() {
        for t in [&b""[..], b"f", b"fo", b"foo", b"foob", &[0, 255, 128, 7]] {
            assert_eq!(decode(&encode(t)).unwrap(), t);
        }
        assert_eq!(encode(b"fo"), "Zm8=");
        assert!(decode("@@").is_none());
    }

    #[test]
    fn so_aceita_png_64() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x40\0\0\0\x40".to_vec();
        assert!(valid(&png));
        png[19] = 0x20;
        assert!(!valid(&png) && !valid(b"GIF89a"));
    }
}
