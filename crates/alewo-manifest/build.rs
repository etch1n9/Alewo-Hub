fn main() {
    println!("cargo:rerun-if-changed=src/alewo.d.ts");

    // Validate that alewo.d.ts contains key interfaces.
    // Types are hand-authored (JSDoc examples can't be auto-generated),
    // so we validate structural presence at build time.
    let dts = std::fs::read_to_string("src/alewo.d.ts").expect("alewo.d.ts must exist");

    let required = [
        "interface Alewo",
        "interface AlewoStash",
        "interface StashPutOptions",
        "interface ParallelCall",
        "callTool",
        "readResource",
        "server(",
    ];

    for keyword in &required {
        assert!(
            dts.contains(keyword),
            "alewo.d.ts must contain '{}' — did you accidentally remove a key type?",
            keyword
        );
    }
}
