//! Core library of the `mini-workspace` fixture.

/// Returns the fixture greeting.
#[must_use]
pub fn greeting() -> &'static str {
    "hello from mini-workspace-core"
}

#[cfg(test)]
mod tests {
    #[test]
    fn greets() {
        assert!(super::greeting().contains("mini-workspace-core"));
    }
}
