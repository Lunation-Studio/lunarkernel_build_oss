# LunarKernel Rust crate

Build the lunar Rust crate into the kernel. It adds driver
abstractions for Rust modules next to the kernel crate; the kernel,
bindings, uapi and macros crates are not changed. Modules opt in
with "rustflags-y += --extern lunar".
