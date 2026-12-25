fn main() {
    #[cfg(feature = "record")]
    typedpg_build::record_queries();
}
