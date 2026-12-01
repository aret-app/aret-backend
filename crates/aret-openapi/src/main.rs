//! Prints the merged OpenAPI spec: `cargo run -p aret-openapi > openapi/aret.json`.

fn main() {
    print!("{}", aret_openapi::spec_json());
}
