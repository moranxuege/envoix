use super::*;

#[test]
fn desktop_and_terminal_qr_use_the_same_padded_modules() {
    let payload = "http://192.168.1.8:8080/s/example";
    let (width, pixels) = render_qr_luma(payload).unwrap();
    let terminal = render_terminal_qr(payload).unwrap();
    assert_eq!(pixels.len(), width * width);
    assert_eq!(terminal.lines().count(), width.div_ceil(2));
    assert_eq!(pixels[4 * width + 4], 0);
    for (row, line) in terminal.lines().enumerate() {
        for (col, symbol) in line.chars().enumerate() {
            for offset in 0..2 {
                let y = row * 2 + offset;
                let dark = symbol == '█' || symbol == ['▀', '▄'][offset];
                if y < 4 || col < 4 || y + 4 >= width || col + 4 >= width {
                    assert!(!dark);
                }
                if y < width {
                    assert_eq!(pixels[y * width + col] == 0, dark);
                }
            }
        }
    }
}

#[test]
fn render_output_contains_only_block_chars_and_newlines() {
    let qr = render_terminal_qr("envoix://invite/v2/opaque").unwrap();
    assert!(
        qr.chars()
            .all(|ch| matches!(ch, '█' | '▀' | '▄' | ' ' | '\n'))
    );
}

#[test]
fn render_all_lines_have_equal_width() {
    let qr = render_terminal_qr("envoix://invite/v2/opaque").unwrap();
    let lines = qr.trim_end_matches('\n').split('\n').collect::<Vec<_>>();
    let widths = lines
        .iter()
        .map(|line| line.chars().count())
        .collect::<Vec<_>>();
    assert!(widths.windows(2).all(|pair| pair[0] == pair[1]));
}
