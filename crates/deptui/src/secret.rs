//! The password prompt's buffer: see [`SecretBuf`].

use zeroize::Zeroizing;

/// A password being typed into the prompt widget.
///
/// A plain `String` here leaked three ways, all of which matter given the
/// lengths the rest of deptui goes to (mlock, zeroize, core dumps
/// disabled):
///
/// 1. `String::push` reallocates as it grows and frees the old buffer
///    without wiping it, scattering plaintext prefixes across the heap.
///    We reserve up front, and grow by hand so the old allocation is
///    zeroed before it is released.
/// 2. Dropping it left the bytes in freed memory. `Zeroizing` wipes them.
/// 3. `InputMode` derives `Debug`, so one stray `tracing::debug!` of the
///    input state would have written the plaintext to `--log-file`. The
///    `Debug` impl below redacts.
#[derive(Clone, Default)]
pub struct SecretBuf(Zeroizing<String>);

/// Reserved capacity. Comfortably longer than any real password, so the
/// grow path below is a safety net rather than a routine occurrence.
const SECRET_BUF_CAPACITY: usize = 512;

impl SecretBuf {
    pub fn new() -> Self {
        Self(Zeroizing::new(String::with_capacity(SECRET_BUF_CAPACITY)))
    }

    pub fn push(&mut self, c: char) {
        if self.0.len() + c.len_utf8() > self.0.capacity() {
            // Grow explicitly: `String::push` would copy into a new
            // allocation and free the old one with the password still in
            // it. Moving the old buffer into a `Zeroizing` wipes it on
            // drop instead.
            let mut bigger =
                String::with_capacity((self.0.capacity() * 2).max(SECRET_BUF_CAPACITY));
            bigger.push_str(&self.0);
            let old = std::mem::replace(&mut *self.0, bigger);
            drop(Zeroizing::new(old));
        }
        self.0.push(c);
    }

    pub fn pop(&mut self) {
        self.0.pop();
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Number of characters, for the masked `•` rendering.
    pub fn char_count(&self) -> usize {
        self.0.chars().count()
    }

    /// Take the inner buffer. Still `Zeroizing`, so whatever the caller
    /// does with it, it is wiped when they drop it.
    pub fn into_inner(self) -> Zeroizing<String> {
        self.0
    }
}

impl From<&str> for SecretBuf {
    fn from(s: &str) -> Self {
        let mut buf = Self::new();
        for c in s.chars() {
            buf.push(c);
        }
        buf
    }
}

/// Comparison against a plain `&str`, for tests and assertions. Not
/// constant-time; never use it to check a password against a secret.
impl PartialEq<str> for SecretBuf {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for SecretBuf {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl std::fmt::Debug for SecretBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBuf(<redacted, {} chars>)", self.char_count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_buf_grows_past_its_reserved_capacity() {
        let mut buf = SecretBuf::new();
        let long = "x".repeat(SECRET_BUF_CAPACITY * 2 + 7);
        for c in long.chars() {
            buf.push(c);
        }
        assert_eq!(buf.as_str(), long);
        assert_eq!(buf.char_count(), long.len());
    }

    #[test]
    fn secret_buf_handles_multibyte_input() {
        let mut buf = SecretBuf::new();
        for c in "pässwörd±é".chars() {
            buf.push(c);
        }
        assert_eq!(buf.as_str(), "pässwörd±é");
        assert_eq!(buf.char_count(), 10);
        buf.pop();
        assert_eq!(buf.as_str(), "pässwörd±");
    }
}
