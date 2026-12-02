//! Reader for Verilog hexadecimal memory images.

use std::io::BufRead;

/// Read hexadecimal words. An `@address` directive sets the next word index.
pub fn read_words(input: impl BufRead) -> Result<Vec<(u64, u64)>, String> {
    let mut result = Vec::new();
    let mut address = 0u64;
    let mut block_comment = false;
    for (line_index, line) in input.lines().enumerate() {
        let line_number = line_index + 1;
        let line = line.map_err(|error| format!("VMEM line {line_number}: {error}"))?;
        let mut remaining = line.as_str();
        while !remaining.is_empty() {
            if block_comment {
                let Some((_, after)) = remaining.split_once("*/") else {
                    break;
                };
                block_comment = false;
                remaining = after;
                continue;
            }

            let (words, comment) = remaining
                .find('/')
                .map_or((remaining, ""), |offset| remaining.split_at(offset));
            for word in words.split_ascii_whitespace() {
                let digits = word.strip_prefix('@').unwrap_or(word);
                let value = u64::from_str_radix(digits, 16)
                    .map_err(|_| format!("VMEM line {line_number}: invalid token {word:?}"))?;
                if word.starts_with('@') {
                    address = value;
                } else {
                    result.push((address, value));
                    address = address
                        .checked_add(1)
                        .ok_or_else(|| format!("VMEM line {line_number}: word index overflow"))?;
                }
            }
            if comment.is_empty() || comment.starts_with("//") {
                break;
            }
            remaining = comment
                .strip_prefix("/*")
                .ok_or_else(|| format!("VMEM line {line_number}: unexpected '/'"))?;
            block_comment = true;
        }
    }
    if block_comment {
        return Err("VMEM: unterminated block comment".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::read_words;

    #[test]
    fn reads_sparse_words_with_comments() {
        let source = b"@10 7ffffffff/* first\nsecond */ 02 // ignored\r\n@2 10\n";
        assert_eq!(
            read_words(&source[..]).unwrap(),
            vec![(0x10, 0x7ffffffff), (0x11, 2), (2, 0x10)]
        );
        assert!(read_words(&b"@g 10"[..]).is_err());
        assert!(read_words(&b"/* truncated"[..]).is_err());
    }
}
