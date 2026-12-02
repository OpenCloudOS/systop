#[cfg_attr(legacy_export, export_name = "_ZN14symbol_fixture18symbol_rust_target17h0123456789abcdefE")]
#[inline(never)]
fn symbol_rust_target(value: u64) -> u64 {
    let mut result = value;
    for i in 0..1000 {
        result = std::hint::black_box(result.wrapping_mul(33).wrapping_add(i));
    }
    result
}

fn main() {
    std::hint::black_box(symbol_rust_target(std::hint::black_box(41)));
}
