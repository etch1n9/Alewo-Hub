//! Search saved plugin catalogs: `search_catalog CATALOG.json... -- "words" "other words"`.
use alewo_manifest::{discovery::search, Manifest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut manifest = Manifest::new();
    let mut files = true;
    for argument in std::env::args().skip(1) {
        if files && argument == "--" {
            files = false;
        } else if files {
            let saved: Manifest = serde_json::from_str(&std::fs::read_to_string(argument)?)?;
            manifest.servers.extend(saved.servers);
        } else {
            println!("{argument}\t{}", search(&manifest, &argument));
        }
    }
    Ok(())
}
