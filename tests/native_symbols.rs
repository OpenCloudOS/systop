#![cfg(feature = "pmu")]

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use blazesym::MaybeDefault;
use blazesym::symbolize::source::{Elf, Kernel, Source};
use blazesym::symbolize::{Input, Symbolized, Symbolizer};
use object::{Object, ObjectSegment, ObjectSymbol};

#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn native_symbol_fixture(value: u64) -> u64 {
    value.wrapping_add(1)
}

fn fixture_offset(path: &Path) -> u64 {
    std::hint::black_box(native_symbol_fixture(std::hint::black_box(41)));
    let data = std::fs::read(path).unwrap();
    let elf = object::File::parse(data.as_slice()).unwrap();
    let symbol = elf
        .symbols()
        .find(|symbol| symbol.name() == Ok("native_symbol_fixture"))
        .unwrap();
    let segment = elf
        .segments()
        .find(|segment| {
            symbol.address() >= segment.address()
                && symbol.address() - segment.address() < segment.file_range().1
        })
        .unwrap();
    symbol.address() - segment.address() + segment.file_range().0
}

fn symbolizer() -> Symbolizer {
    Symbolizer::builder()
        .enable_code_info(false)
        .enable_inlined_fns(false)
        .enable_demangling(true)
        .enable_auto_reload(false)
        .build()
}

#[test]
fn validated_inode_supports_batch_file_offset_symbolization() {
    let path = std::env::current_exe().unwrap().canonicalize().unwrap();
    let offset = fixture_offset(&path);
    let handle = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&path)
        .unwrap();
    let metadata = handle.metadata().unwrap();
    assert!(metadata.is_file());
    let file = File::open(format!("/proc/self/fd/{}", handle.as_raw_fd())).unwrap();
    let actual = file.metadata().unwrap();
    assert_eq!(
        (actual.dev(), actual.ino()),
        (metadata.dev(), metadata.ino())
    );
    let mut elf = Elf::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
    elf.debug_syms = false;
    let source = Source::Elf(elf);
    let resolver = symbolizer();
    let results = resolver
        .symbolize(&source, Input::FileOffset(&[offset, offset, u64::MAX]))
        .unwrap();
    assert_eq!(results.len(), 3);
    for result in &results[..2] {
        let Symbolized::Sym(symbol) = result else {
            panic!("fixture should resolve: {result:?}");
        };
        assert_eq!(symbol.name, "native_symbol_fixture");
        assert_eq!(symbol.offset, 0);
        assert!(symbol.code_info.is_none());
        assert!(symbol.inlined.is_empty());
    }
    assert!(matches!(results[2], Symbolized::Unknown(_)));
}

#[test]
fn explicit_kernel_symbols_do_not_need_vmlinux_discovery() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kallsyms");
    std::fs::write(
        &path,
        "ffff00001000 T fixture_kernel\nffff00002000 T fixture_next\n",
    )
    .unwrap();
    let source = Source::Kernel(Kernel {
        kallsyms: MaybeDefault::Some(path),
        vmlinux: MaybeDefault::None,
        debug_syms: false,
        ..Kernel::default()
    });
    let resolver = symbolizer();
    let result = resolver
        .symbolize_single(&source, Input::AbsAddr(0xffff00001234))
        .unwrap();
    let Symbolized::Sym(symbol) = result else {
        panic!("kernel fixture should resolve: {result:?}");
    };
    assert_eq!(symbol.name, "fixture_kernel");
    assert_eq!(symbol.offset, 0x234);
}

#[test]
fn fixture_symbol_report() {
    use object::SymbolKind;
    use systop::daemon::pmu::perf::{
        MemMapping, PERF_COUNT_HW_CPU_CYCLES, PERF_SAMPLE_IP, PERF_SAMPLE_TID, PERF_SAMPLE_TIME,
        PerfDataWriter, new_hw_freq_attr,
    };
    let Ok(directory) = std::env::var("SYMBOL_FIXTURES_DIR") else {
        return;
    };
    let report_path = std::env::var("SYMBOL_REPORT_PATH").unwrap();
    let mut report = Vec::new();
    for entry in std::fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some() || !path.is_file() {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let Ok(elf) = object::File::parse(bytes.as_slice()) else {
            continue;
        };
        let symbols: Vec<_> = elf
            .symbols()
            .filter(|symbol| {
                symbol.is_definition()
                    && symbol.kind() == SymbolKind::Text
                    && symbol.size() > 1
                    && symbol.name().is_ok_and(|name| {
                        name.contains("symbol_fixture_c_target")
                            || name.contains("symbol_cpp_target")
                            || name.contains("symbol_rust_target")
                    })
            })
            .collect();
        assert!(!symbols.is_empty(), "no symbols in {}", path.display());
        let perf_path = path.with_extension("perf.data");
        let attr = new_hw_freq_attr(
            PERF_COUNT_HW_CPU_CYCLES,
            99,
            PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_TIME,
        );
        let mut writer = PerfDataWriter::create(&perf_path, attr).unwrap();
        writer.write_comm_record(10, 10, "fixture").unwrap();
        let mut samples = Vec::new();
        let resolver = symbolizer();
        for (segment_index, segment) in elf.segments().enumerate() {
            let (pgoff, len) = segment.file_range();
            let base = 0x10000000 + segment_index as u64 * 0x1000000;
            writer
                .write_mmap_record(
                    10,
                    10,
                    0,
                    &MemMapping {
                        addr: base,
                        len,
                        pgoff,
                        is_exec: true,
                        filename: path.to_string_lossy().into_owned(),
                    },
                )
                .unwrap();
            for symbol in &symbols {
                if symbol.address() < segment.address()
                    || symbol.address() - segment.address() >= len
                {
                    continue;
                }
                for offset in [0, 1] {
                    let address = symbol.address() + offset;
                    let ip = base + address - segment.address();
                    let file_offset = pgoff + address - segment.address();
                    let source = Source::Elf(Elf::new(&path));
                    let result = resolver
                        .symbolize_single(&source, Input::FileOffset(file_offset))
                        .unwrap();
                    let Symbolized::Sym(resolved) = result else {
                        panic!("fixture failed: {result:?}");
                    };
                    assert_eq!(resolved.addr, symbol.address());
                    assert_eq!(resolved.offset as u64, offset);
                    assert!(resolved.code_info.is_none() && resolved.inlined.is_empty());
                    writer
                        .write_stack_sample_borrowed(
                            10,
                            10,
                            1000 + samples.len() as u64,
                            0,
                            ip,
                            &[],
                        )
                        .unwrap();
                    samples.push(serde_json::json!({"ip":format!("0x{ip:x}"),"address":format!("0x{:x}",resolved.addr),
                        "offset":format!("0x{:x}",resolved.offset),"name":resolved.name,"module":path,
                        "raw_name":symbol.name().unwrap()}));
                }
            }
        }
        writer.finalize().unwrap();
        report.push(serde_json::json!({"path":path,"perf_data":perf_path,"samples":samples}));
    }
    assert!(!report.is_empty());
    std::fs::write(report_path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
}

#[test]
fn debuglink_symbols_are_loaded_and_crc_mismatch_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fixture");
    let debug = directory.path().join("fixture.debug");
    std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
    let offset = fixture_offset(&path);
    for arguments in [
        vec!["--only-keep-debug", "fixture", "fixture.debug"],
        vec!["--strip-all", "fixture"],
        vec!["--add-gnu-debuglink=fixture.debug", "fixture"],
    ] {
        assert!(
            std::process::Command::new("objcopy")
                .current_dir(directory.path())
                .args(arguments)
                .status()
                .unwrap()
                .success()
        );
    }
    let source = Source::Elf(Elf::new(&path));
    let resolver = symbolizer();
    let result = resolver
        .symbolize_single(&source, Input::FileOffset(offset))
        .unwrap();
    let Symbolized::Sym(symbol) = result else {
        panic!("debug symbol should resolve: {result:?}");
    };
    assert_eq!(symbol.name, "native_symbol_fixture");
    use std::io::Write;
    File::options()
        .append(true)
        .open(&debug)
        .unwrap()
        .write_all(b"CRC mismatch")
        .unwrap();
    assert!(
        symbolizer()
            .symbolize_single(&source, Input::FileOffset(offset))
            .is_err()
    );
}

#[test]
fn empty_debug_directories_do_not_disable_automatic_dwp_access() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fixture");
    std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
    let offset = fixture_offset(&path);
    std::fs::write(directory.path().join("fixture.dwp"), b"not an ELF").unwrap();
    let resolver = Symbolizer::builder()
        .enable_code_info(false)
        .enable_inlined_fns(false)
        .set_debug_dirs(Some(Vec::<std::path::PathBuf>::new()))
        .build();
    let source = Source::Elf(Elf::new(&path));
    assert!(
        resolver
            .symbolize_single(&source, Input::FileOffset(offset))
            .is_err(),
        "debug_syms=true still opens the unsolicited malformed .dwp"
    );
    let mut elf = Elf::new(&path);
    elf.debug_syms = false;
    let result = resolver
        .symbolize_single(&Source::Elf(elf), Input::FileOffset(offset))
        .unwrap();
    assert!(matches!(result, Symbolized::Sym(_)));
}
