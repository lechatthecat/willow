# Rust records containing owned handles

Run `willow run` in this directory. Both synchronous and asynchronous Rust
functions return a record with direct, optional and result-wrapped opaque
handles. Willow reads and closes each handle. Expected output is `40`, `41`,
`42`, repeated twice on separate lines.

These records can be returned from Rust. Passing them back as Rust input is
diagnosed because a shared record cannot transfer ownership of its handles;
pass a handle directly or borrow it with a Rust `&Handle` parameter instead.
