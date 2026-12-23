fn greeting() -> &'static str {
    "minimal-bin: no dependencies, no build script"
}

fn main() {
    println!("{}", greeting());
}

#[cfg(test)]
mod tests {
    #[test]
    fn greets() {
        assert!(super::greeting().contains("minimal-bin"));
    }
}
