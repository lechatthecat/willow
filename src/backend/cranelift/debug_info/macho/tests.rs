#![allow(
    clippy::unwrap_used,
    reason = "Object fixtures fail on malformed metadata"
)]
use super::*;
use object::{ObjectSymbol, RelocationTarget, SymbolKind, SymbolScope, write};

fn fixture(
    architecture: Architecture,
    count: usize,
    prefix: usize,
    gap: usize,
    split: bool,
) -> Vec<u8> {
    let mut object = write::Object::new(
        object::BinaryFormat::MachO,
        architecture,
        Endianness::Little,
    );
    let data = object.add_section(b"__DATA".to_vec(), b"__data".to_vec(), SectionKind::Data);
    object.set_section_data(data, vec![0; prefix + 32], 8);
    let data_symbol = object.add_symbol(write::Symbol {
        name: b"data".to_vec(),
        value: 0,
        size: 8,
        kind: SymbolKind::Data,
        scope: SymbolScope::Compilation,
        weak: false,
        section: write::SymbolSection::Section(data),
        flags: object::SymbolFlags::None,
    });
    let mut code = object.add_section(b"__TEXT".to_vec(), b"__text".to_vec(), SectionKind::Text);
    object.set_section_data(code, vec![0; gap], 16);
    let mut functions = Vec::new();
    for index in 0..count {
        if split && index > 0 {
            code = object.add_section(
                b"__TEXT".to_vec(),
                format!("__code{index}").into_bytes(),
                SectionKind::Text,
            );
            object.set_section_data(code, vec![0; gap], 16);
        }
        let value = object.append_section_data(code, &[0; 16], 16);
        functions.push(object.add_symbol(write::Symbol {
            name: format!("f{index}").into_bytes(),
            value,
            size: 16,
            kind: SymbolKind::Text,
            scope: SymbolScope::Compilation,
            weak: false,
            section: write::SymbolSection::Section(code),
            flags: object::SymbolFlags::None,
        }));
    }
    let undefined = object.add_symbol(write::Symbol {
        name: b"undefined".to_vec(),
        value: 0,
        size: 0,
        kind: SymbolKind::Text,
        scope: SymbolScope::Unknown,
        weak: false,
        section: write::SymbolSection::Undefined,
        flags: object::SymbolFlags::None,
    });
    let absolute = object.add_symbol(write::Symbol {
        name: b"absolute".to_vec(),
        value: 23,
        size: 0,
        kind: SymbolKind::Text,
        scope: SymbolScope::Compilation,
        weak: false,
        section: write::SymbolSection::Absolute,
        flags: object::SymbolFlags::None,
    });
    let flags = object::RelocationFlags::Generic {
        kind: object::RelocationKind::Absolute,
        encoding: object::RelocationEncoding::Generic,
        size: 64,
    };
    for name in [
        "__debug_info",
        "__debug_line",
        "__debug_loc",
        "__debug_ranges",
        "__debug_frame",
    ] {
        let section = object.add_section(
            b"__DWARF".to_vec(),
            name.as_bytes().to_vec(),
            SectionKind::Debug,
        );
        object.set_section_data(section, vec![0; (count * 3 + 6) * 8], 1);
        for (index, &symbol) in functions.iter().enumerate() {
            for (slot, addend) in [0, 3, -1].into_iter().enumerate() {
                object
                    .add_relocation(
                        section,
                        write::Relocation {
                            offset: ((index * 3 + slot) * 8) as u64,
                            symbol,
                            addend,
                            flags,
                        },
                    )
                    .unwrap();
            }
        }
        for (slot, symbol) in [data_symbol, undefined, absolute].into_iter().enumerate() {
            object
                .add_relocation(
                    section,
                    write::Relocation {
                        offset: ((count * 3 + slot) * 8) as u64,
                        symbol,
                        addend: 7,
                        flags,
                    },
                )
                .unwrap();
        }
        let section_symbol = object.section_symbol(code);
        object
            .add_relocation(
                section,
                write::Relocation {
                    offset: ((count * 3 + 3) * 8) as u64,
                    symbol: section_symbol,
                    addend: 9,
                    flags,
                },
            )
            .unwrap();
        object
            .add_relocation_with_subtractor(
                section,
                write::Relocation {
                    offset: ((count * 3 + 4) * 8) as u64,
                    symbol: functions[0],
                    addend: 5,
                    flags,
                },
                Some(functions[count - 1]),
            )
            .unwrap();
        object
            .add_relocation(
                section,
                write::Relocation {
                    offset: ((count * 3 + 5) * 8) as u64,
                    symbol: functions[0],
                    addend: 11,
                    flags: object::RelocationFlags::Generic {
                        kind: object::RelocationKind::Absolute,
                        encoding: object::RelocationEncoding::Generic,
                        size: 32,
                    },
                },
            )
            .unwrap();
    }
    // A code pointer in ordinary program data must retain its symbol relocation.
    object
        .add_relocation(
            data,
            write::Relocation {
                offset: 0,
                symbol: functions[0],
                addend: 13,
                flags,
            },
        )
        .unwrap();
    object.write().unwrap()
}

#[test]
fn macho_dwarf_addresses_cover_layouts_without_changing_other_relocations() {
    for architecture in [Architecture::Aarch64, Architecture::X86_64] {
        for count in [1, 2, 4, 8, 16, 32, 64, 128] {
            for prefix in [0, 73] {
                for gap in [0, 11] {
                    for split in [false, true] {
                        let before = fixture(architecture, count, prefix, gap, split);
                        let mut bytes = before.clone();
                        let changed = resolve_code_addresses(&mut bytes).unwrap();
                        assert_eq!(changed, count * 3 * 5);
                        assert_eq!(bytes.len(), before.len());
                        let old = object::File::parse(before.as_slice()).unwrap();
                        let new = object::File::parse(bytes.as_slice()).unwrap();
                        for section in old.sections() {
                            let updated = new.section_by_index(section.index()).unwrap();
                            let mut expected = section.data().unwrap().to_vec();
                            if section.segment_name().unwrap() == Some("__DWARF") {
                                let relocations: std::collections::HashMap<_, _> =
                                    updated.relocations().collect();
                                for (offset, relocation) in section.relocations() {
                                    if (offset as usize) < count * 3 * 8 {
                                        let RelocationTarget::Symbol(index) = relocation.target()
                                        else {
                                            panic!("expected code symbol")
                                        };
                                        let symbol = old.symbol_by_index(index).unwrap();
                                        let offset = offset as usize;
                                        let addend = u64::from_le_bytes(
                                            expected[offset..offset + 8].try_into().unwrap(),
                                        );
                                        let address = symbol.address().wrapping_add(addend);
                                        expected[offset..offset + 8]
                                            .copy_from_slice(&address.to_le_bytes());
                                        assert_eq!(
                                            relocations[&(offset as u64)].target(),
                                            RelocationTarget::Section(
                                                symbol.section_index().unwrap()
                                            )
                                        );
                                    }
                                }
                            }
                            assert_eq!(updated.data().unwrap(), expected);
                            let object::File::MachO64(old) = &old else {
                                unreachable!()
                            };
                            let object::File::MachO64(new) = &new else {
                                unreachable!()
                            };
                            let section = old.section_by_index(section.index()).unwrap();
                            let updated = new.section_by_index(section.index()).unwrap();
                            for (old_reloc, new_reloc) in section
                                .macho_relocations()
                                .unwrap()
                                .iter()
                                .zip(updated.macho_relocations().unwrap())
                            {
                                let old_info = old_reloc.info(old.endian());
                                if section.segment_name().unwrap() != Some("__DWARF")
                                    || old_info.r_address as usize >= count * 3 * 8
                                {
                                    assert_eq!(
                                        object::bytes_of(old_reloc),
                                        object::bytes_of(new_reloc)
                                    );
                                }
                            }
                        }
                        // Local references are already complete; a second pass is a no-op.
                        let once = bytes.clone();
                        assert_eq!(resolve_code_addresses(&mut bytes).unwrap(), 0);
                        assert_eq!(bytes, once);
                        eprintln!(
                            "Mach-O {architecture:?}: functions={count} prefix={prefix} gap={gap} split={split}, resolved={changed}"
                        );
                    }
                }
            }
        }
    }
}
