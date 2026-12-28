//! `allowed.txt` is what the generator writes.

#[test]
fn the_allow_list_is_up_to_date() {
    let catalog = typedpg_analyzer::PgCatalog::new().unwrap();
    assert!(
        typedpg_seed::allow_list(&catalog)
            == include_str!("../../typedpg_analyzer/src/eval/allowed.txt"),
        "run `cargo run -p typedpg_seed -- allowed`"
    );
}
