//! Text of PDF files.

use crate::extract::clean_text;

/// The words of a PDF, page by page. Fails with a reason a user can act on.
pub fn pdf_pages(bytes: &[u8]) -> Result<Vec<String>, String> {
    // The parser panics on some malformed files; that must stay an error
    // about this one file.
    let parsed = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(bytes));
    let pages = match parsed {
        Ok(Ok(pages)) => pages,
        Ok(Err(e)) => return Err(format!("the PDF could not be read: {e}")),
        Err(_) => return Err("the PDF could not be read: it is damaged or unusual".into()),
    };
    let pages: Vec<String> = pages.iter().map(|p| tidy(p)).collect();
    if pages.iter().all(String::is_empty) {
        return Err("the PDF holds no text (it is probably a scan)".into());
    }
    Ok(pages)
}

/// Undo typesetting: ligatures drawn as one glyph, runs of spaces, and the
/// blank lines that positioned text leaves behind.
fn tidy(page: &str) -> String {
    let mut out = page.to_string();
    for (glyph, letters) in [
        ("\u{fb00}", "ff"),
        ("\u{fb01}", "fi"),
        ("\u{fb02}", "fl"),
        ("\u{fb03}", "ffi"),
        ("\u{fb04}", "ffl"),
    ] {
        out = out.replace(glyph, letters);
    }
    let lines: Vec<String> = out
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    clean_text(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typesetting_is_undone() {
        assert_eq!(
            tidy("  e\u{fb03}cient   code \n   \n\n\n  next "),
            "efficient code\n\nnext"
        );
    }

    #[test]
    fn a_file_that_is_not_a_pdf_is_an_error_not_a_crash() {
        assert!(pdf_pages(b"%PDF-1.7\n\x00\x01\x02").is_err());
        assert!(pdf_pages(b"").is_err());
    }
}
