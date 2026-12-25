Changed

- Clippy and rustfmt pass on Rust 1.101: two `bool::then` calls in `tga eval` scoring became `then_some`, and three test files were reformatted. No behaviour change (Refs #352).
