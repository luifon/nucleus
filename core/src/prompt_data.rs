//! Bound external text in a code-owned prompt block.

/// Data markers for one brief.
pub struct Fence {
    nonce: String,
}

impl Fence {
    pub fn new() -> Self {
        Fence { nonce: uuid::Uuid::new_v4().simple().to_string()[..16].to_string() }
    }

    /// `text` between this fence's markers. Line breaks are normalized
    /// (`\r`, U+0085, U+2028, U+2029 become `\n`), the nonce is replaced,
    /// runs of three or more `<` or `>` are broken with spaces, and lines
    /// that start like the output markers (`===`) get a `> `
    /// prefix. So nothing inside can close the block or start a marker line.
    pub fn wrap(&self, label: &str, text: &str) -> String {
        let label: String = label.chars().filter(|c| !c.is_control() && *c != '<' && *c != '>').collect();
        let text = text.replace("\r\n", "\n").replace(['\r', '\u{85}', '\u{2028}', '\u{2029}'], "\n");
        let text = text.replace(&self.nonce, "[nonce]");
        let mut body = String::with_capacity(text.len());
        for c in text.chars() {
            if (c == '<' && body.ends_with("<<")) || (c == '>' && body.ends_with(">>")) {
                body.push(' ');
            }
            body.push(c);
        }
        let body: Vec<String> = body
            .split('\n')
            .map(|l| if l.trim_start().starts_with("===") { format!("> {l}") } else { l.to_string() })
            .collect();
        format!("<<<DATA-{n} {label}>>>\n{body}\n<<<END-DATA-{n}>>>", n = self.nonce, body = body.join("\n"))
    }

    pub fn open_marker(&self) -> String {
        format!("<<<DATA-{}", self.nonce)
    }
}

impl Default for Fence {
    fn default() -> Self {
        Self::new()
    }
}
