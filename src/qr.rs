use qrcode::render::unicode;
use qrcode::{EcLevel, QrCode};

pub fn render_terminal_qr(content: &str) -> Result<String, String> {
    let code = QrCode::with_error_correction_level(content.as_bytes(), EcLevel::L)
        .map_err(|err| format!("QR 코드를 생성하지 못했습니다: {err}"))?;

    let rendered = code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build();

    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_multiline_unicode_qr() {
        let qr = render_terminal_qr("https://example.trycloudflare.com/abc123").unwrap();
        assert!(qr.lines().count() > 10);
        assert!(qr.chars().any(|c| matches!(c, '▀' | '▄' | '█' | ' ')));
    }
}
