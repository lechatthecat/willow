//! Mach-O DWARF uses object addresses before dsymutil applies the debug map.
use anyhow::{Context, ensure};
use object::{Architecture, Endianness, Object, ObjectSection, SectionKind, macho, pod::Pod};

struct Section {
    data: usize,
    size: usize,
    relocations: usize,
    count: usize,
    debug: bool,
    code: bool,
}

fn read<T: Pod + Copy>(bytes: &[u8], offset: usize) -> anyhow::Result<T> {
    object::Bytes(bytes)
        .read_at::<T>(offset)
        .copied()
        .map_err(|()| anyhow::anyhow!("invalid emitted Mach-O record at {offset}"))
}

/// Convert symbol-relative code references to local section relocations, with
/// their complete object address stored in DWARF. dsymutil relocates a function
/// by its binary-address minus object-address delta; zero-based symbol addends
/// make distinct functions appear at the same address after that adjustment.
///
/// The writer determines section addresses during serialization. Resolve once
/// afterwards, using its final layout rather than duplicating its alignment
/// rules. Only section descriptors are retained: symbols and relocations are
/// read by index while patching the existing buffer, in O(sections + relocations)
/// time and O(sections) auxiliary memory, without copying native code.
pub(super) fn resolve_code_addresses(bytes: &mut [u8]) -> anyhow::Result<usize> {
    let object::File::MachO64(file) = object::File::parse(&*bytes)? else {
        anyhow::bail!("expected a 64-bit Mach-O object");
    };
    ensure!(file.is_little_endian(), "unsupported Mach-O byte order");
    let endian = file.endian();
    let architecture = file.architecture();
    let sections = file
        .sections()
        .map(|section| {
            let header = section.macho_section();
            Ok(Section {
                data: usize::try_from(header.offset.get(endian))?,
                size: usize::try_from(section.size())?,
                relocations: usize::try_from(header.reloff.get(endian))?,
                count: usize::try_from(header.nreloc.get(endian))?,
                debug: section.segment_name()? == Some("__DWARF"),
                code: section.kind() == SectionKind::Text,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut commands = file.macho_load_commands()?;
    let mut symbols = None;
    while let Some(command) = commands.next()? {
        if let Some(table) = command.symtab()? {
            symbols = Some((
                usize::try_from(table.symoff.get(endian))?,
                table.nsyms.get(endian),
            ));
        }
    }
    let Some((symbol_offset, symbol_count)) = symbols else {
        return Ok(0);
    };
    let mut resolved = 0;
    for section in sections.iter().filter(|section| section.debug) {
        let mut skip_pair = false;
        for index in 0..section.count {
            let offset = section.relocations + index * size_of::<macho::Relocation<Endianness>>();
            let mut relocation = read::<macho::Relocation<Endianness>>(bytes, offset)?.info(endian);
            if skip_pair {
                skip_pair = false;
                continue;
            }
            if match architecture {
                Architecture::Aarch64 => matches!(
                    relocation.r_type,
                    macho::ARM64_RELOC_SUBTRACTOR | macho::ARM64_RELOC_ADDEND
                ),
                Architecture::X86_64 => relocation.r_type == macho::X86_64_RELOC_SUBTRACTOR,
                _ => false,
            } {
                skip_pair = true;
                continue;
            }
            // DWARF section offsets and relative/paired relocations retain
            // their original meanings. Both supported CPUs encode UNSIGNED
            // absolute relocations as type zero.
            if !relocation.r_extern
                || relocation.r_pcrel
                || relocation.r_type.0 != 0
                || relocation.r_length != 3
            {
                continue;
            }
            ensure!(
                relocation.r_symbolnum < symbol_count,
                "invalid Mach-O debug symbol"
            );
            let symbol = read::<macho::Nlist64<Endianness>>(
                bytes,
                symbol_offset
                    + usize::try_from(relocation.r_symbolnum)?
                        * size_of::<macho::Nlist64<Endianness>>(),
            )?;
            if symbol.n_type.is_stab() || symbol.n_type.typ() != macho::N_SECT {
                continue;
            }
            let target = usize::from(symbol.n_sect)
                .checked_sub(1)
                .and_then(|index| sections.get(index))
                .context("invalid Mach-O debug target section")?;
            if !target.code {
                continue;
            }
            let relative = usize::try_from(relocation.r_address)?;
            ensure!(
                relative <= section.size && section.size - relative >= 8,
                "invalid Mach-O debug address"
            );
            let address_offset = section.data + relative;
            let addend = u64::from_le_bytes(read::<[u8; 8]>(bytes, address_offset)?);
            // Mach-O implicit addends use wrapping address arithmetic, which
            // also preserves negative displacements encoded in two's complement.
            let address = symbol.n_value.get(endian).wrapping_add(addend);
            bytes[address_offset..address_offset + 8].copy_from_slice(&address.to_le_bytes());
            relocation.r_extern = false;
            relocation.r_symbolnum = u32::from(symbol.n_sect);
            bytes[offset..offset + 8]
                .copy_from_slice(object::bytes_of(&relocation.relocation(endian)));
            resolved += 1;
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests;
