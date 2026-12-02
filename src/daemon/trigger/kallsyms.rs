// Kernel symbol resolver shared across trigger rules.
//
// Loads `/proc/kallsyms` once at init time and offers O(log n) lookups of
// the form "symbol+0x<offset>" for a given address. Callers that cannot
// load the table (typically because `kptr_restrict` is set) can still
// emit raw hexadecimal addresses as a fallback.

use std::io::BufRead;

use anyhow::Result;

/// A simple kernel symbol table for resolving stack addresses.
pub(crate) struct KallsymsResolver {
    /// Sorted by address: (addr, name)
    symbols: Vec<(u64, String)>,
}

impl KallsymsResolver {
    /// Load the kernel symbol table from `/proc/kallsyms`.
    /// Requires root or `kptr_restrict == 0`.
    pub(crate) fn load() -> Result<Self> {
        let file = std::fs::File::open("/proc/kallsyms")
            .map_err(|e| anyhow::anyhow!("failed to open /proc/kallsyms: {}", e))?;
        let reader = std::io::BufReader::new(file);

        let mut symbols = Vec::with_capacity(100_000);

        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => continue,
            };

            // Format: "ffffffff81000000 T _text"
            let mut parts = line.splitn(4, ' ');
            let addr_str = match parts.next() {
                Some(s) => s,
                None => continue,
            };
            let _type_char = parts.next(); // skip type
            let name = match parts.next() {
                Some(s) => s,
                None => continue,
            };

            let addr = match u64::from_str_radix(addr_str, 16) {
                Ok(a) if a > 0 => a, // skip zero addresses (kptr_restrict)
                _ => continue,
            };

            symbols.push((addr, name.to_string()));
        }

        symbols.sort_by_key(|&(addr, _)| addr);

        if symbols.is_empty() {
            anyhow::bail!("/proc/kallsyms has no resolved addresses (kptr_restrict enabled?)");
        }

        log::info!(
            "Loaded {} kernel symbols from /proc/kallsyms",
            symbols.len()
        );
        Ok(Self { symbols })
    }

    /// Resolve a kernel address to "symbol+offset" format.
    /// Returns "0xaddr" if the address cannot be resolved.
    pub(crate) fn resolve(&self, addr: u64) -> String {
        if addr == 0 {
            return "0x0".to_string();
        }

        // Binary search for the largest symbol address <= addr
        match self.symbols.binary_search_by_key(&addr, |&(a, _)| a) {
            Ok(idx) => {
                // Exact match
                self.symbols[idx].1.clone()
            }
            Err(idx) => {
                if idx == 0 {
                    // addr is smaller than all symbols
                    format!("0x{:x}", addr)
                } else {
                    let (sym_addr, ref sym_name) = self.symbols[idx - 1];
                    let offset = addr - sym_addr;
                    if offset < 0x10000 {
                        // Reasonable offset — likely within the same function
                        format!("{}+0x{:x}", sym_name, offset)
                    } else {
                        // Too far from any known symbol
                        format!("0x{:x}", addr)
                    }
                }
            }
        }
    }
}
