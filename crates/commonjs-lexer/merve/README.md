# merve

`merve.h`, `merve_c.h` and `merve.cpp` are the unmodified sources of the
[`merve`](https://crates.io/crates/merve) crate, version 1.2.4, from
<https://github.com/nodejs/merve>. The license is `Apache-2.0 OR MIT`.

We don't use the crate itself, because its build script links the libraries of the wasm32-wasip1
sysroot for every WASI target.
