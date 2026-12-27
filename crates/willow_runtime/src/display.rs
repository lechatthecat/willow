//! Shared iterative rendering of standard containers.
use willow_abi::display as d;

#[cfg(test)]
thread_local! { static COUNTS: std::cell::Cell<(usize,usize)> = const { std::cell::Cell::new((0,0)) }; }

enum Frame {
    Value {
        word: i64,
        payload: i64,
        node: usize,
        inline: bool,
    },
    Array {
        handle: *mut u8,
        index: i64,
        len: i64,
        child: usize,
    },
    Map {
        entries: std::vec::IntoIter<(String, i64)>,
        child: usize,
        first: bool,
    },
    Close(&'static str),
}

/// Render a value described by immutable compiler-owned metadata.
/// # Safety
/// `shape` points to valid five-word nodes. All reachable handles are live and
/// match their descriptors. Scalar options pass tag/payload, other values pass
/// their storage word. The caller retains its normal GC roots across this call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_container_to_string(
    word: i64,
    payload: i64,
    shape: *const u64,
) -> *mut u8 {
    let mut out = String::new();
    {
        let _guard = crate::preempt::NoPollGuard::enter();
        let mut frames = vec![Frame::Value {
            word,
            payload,
            node: 0,
            inline: true,
        }];
        while let Some(frame) = frames.pop() {
            #[cfg(test)]
            COUNTS.with(|c| {
                let (steps, peak) = c.get();
                c.set((steps + 1, peak.max(frames.len() + 1)));
            });
            match frame {
                Frame::Close(text) => out.push_str(text),
                Frame::Array {
                    handle,
                    index,
                    len,
                    child,
                } => {
                    if index == len {
                        out.push(']');
                        continue;
                    }
                    if index > 0 {
                        out.push_str(", ");
                    }
                    // SAFETY: The descriptor supplies a live array and the cursor is in bounds.
                    let word = unsafe { crate::array::display_word(handle, index) };
                    frames.push(Frame::Array {
                        handle,
                        index: index + 1,
                        len,
                        child,
                    });
                    frames.push(Frame::Value {
                        word,
                        payload: 0,
                        node: child,
                        inline: false,
                    });
                }
                Frame::Map {
                    mut entries,
                    child,
                    first,
                } => {
                    if let Some((key, word)) = entries.next() {
                        if !first {
                            out.push_str(", ");
                        }
                        out.push_str(&key);
                        out.push_str(": ");
                        frames.push(Frame::Map {
                            entries,
                            child,
                            first: false,
                        });
                        frames.push(Frame::Value {
                            word,
                            payload: 0,
                            node: child,
                            inline: false,
                        });
                    } else {
                        out.push('}');
                    }
                }
                Frame::Value {
                    mut word,
                    mut payload,
                    node,
                    inline,
                } => {
                    // SAFETY: Compiler metadata contains this immutable node.
                    let row =
                        unsafe { std::slice::from_raw_parts(shape.add(node * d::WORDS), d::WORDS) };
                    let child = row[1] as usize;
                    match row[0] {
                        d::ARRAY => {
                            out.push('[');
                            // SAFETY: The descriptor guarantees a live array handle.
                            let len = unsafe { crate::array::array_len(word as *mut u8) };
                            frames.push(Frame::Array {
                                handle: word as *mut u8,
                                index: 0,
                                len,
                                child,
                            });
                        }
                        d::MAP => {
                            out.push('{');
                            // SAFETY: The child node and map handle follow the descriptor contract.
                            let kind = unsafe { *shape.add(child * d::WORDS) } as i64;
                            // SAFETY: The no-poll guard keeps all snapshot handles stationary.
                            let entries =
                                unsafe { crate::map::display_entries(word as *mut u8, kind) };
                            frames.push(Frame::Map {
                                entries: entries.into_iter(),
                                child: row[2] as usize,
                                first: true,
                            });
                        }
                        d::OPTION_NULLABLE => {
                            if word == 0 {
                                out.push_str("None");
                            } else {
                                out.push_str("Some(");
                                frames.push(Frame::Close(")"));
                                frames.push(Frame::Value {
                                    word,
                                    payload: 0,
                                    node: child,
                                    inline: false,
                                });
                            }
                        }
                        d::OPTION_PAIR | d::OPTION_BOXED => {
                            if row[0] == d::OPTION_BOXED || !inline {
                                let base = word as *const u8;
                                // SAFETY: Stored options have a tag word, and Some has the declared payload.
                                word = unsafe { base.cast::<i64>().read() };
                                if word == 0 {
                                    // SAFETY: The Some payload offset is supplied by the compiler layout.
                                    payload =
                                        unsafe { base.add(row[3] as usize).cast::<i64>().read() };
                                    if row[4] != 0 {
                                        // SAFETY: Inline scalar-pair payloads occupy two words.
                                        let high = unsafe {
                                            base.add(row[3] as usize + 8).cast::<i64>().read()
                                        };
                                        out.push_str("Some(");
                                        frames.push(Frame::Close(")"));
                                        frames.push(Frame::Value {
                                            word: payload,
                                            payload: high,
                                            node: child,
                                            inline: true,
                                        });
                                        continue;
                                    }
                                }
                            }
                            if word != 0 {
                                out.push_str("None");
                            } else {
                                out.push_str("Some(");
                                frames.push(Frame::Close(")"));
                                frames.push(Frame::Value {
                                    word: payload,
                                    payload: 0,
                                    node: child,
                                    inline: false,
                                });
                            }
                        }
                        kind => {
                            // SAFETY: The leaf descriptor matches the scalar or live String word.
                            out.push_str(&unsafe {
                                crate::array::element_word_to_string(word, kind as i64)
                            });
                        }
                    }
                }
            }
        }
    }
    // Every source read is complete; allocation may now move the rooted inputs.
    crate::string::willow_string_from_str(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_depth_and_fanout_counts() {
        let _runtime = crate::gc::isolated_runtime();
        for depth in [1, 8, 64, 512] {
            let mut shape = Vec::new();
            for i in 0..depth {
                shape.extend([d::OPTION_NULLABLE, (i + 1) as u64, 0, 0, 0]);
            }
            shape.extend([willow_abi::collection_element::STRING as u64, 0, 0, 0, 0]);
            let value = crate::string::willow_string_from_str("x");
            COUNTS.with(|c| c.set((0, 0)));
            // SAFETY: Nullable layers share this live non-null String, without allocations during traversal.
            let text = unsafe { willow_container_to_string(value as i64, 0, shape.as_ptr()) };
            // SAFETY: Rendering returned a live String and no allocation intervenes.
            let text = unsafe { crate::string::willow_string_as_str(text) };
            assert_eq!(text.len(), depth * 6 + 3);
            let (steps, frames) = COUNTS.with(|c| c.get());
            assert_eq!(steps, depth * 2 + 1);
            assert_eq!(frames, depth + 1);
            eprintln!(
                "display depth={depth} nodes={} bytes={} steps={steps} frames={frames}",
                depth + 1,
                text.len()
            );
        }
        for width in [1, 16, 256, 4096] {
            let shape = [
                d::ARRAY,
                1,
                0,
                0,
                0,
                willow_abi::collection_element::I64 as u64,
                0,
                0,
                0,
                0,
            ];
            // SAFETY: Scalar array storage is initialized and no allocation occurs before rendering.
            let array = unsafe { crate::array::willow_array_new(width, 0) };
            for i in 0..width {
                // SAFETY: The initialized array has width elements.
                unsafe { crate::array::willow_array_set(array, i, 1) };
            }
            COUNTS.with(|c| c.set((0, 0)));
            // SAFETY: The descriptor matches this live scalar array.
            let text = unsafe { willow_container_to_string(array as i64, 0, shape.as_ptr()) };
            // SAFETY: No allocation intervenes after the returned String.
            let text = unsafe { crate::string::willow_string_as_str(text) };
            let (steps, frames) = COUNTS.with(|c| c.get());
            assert_eq!(steps, width as usize * 2 + 2);
            assert_eq!(frames, 2);
            assert_eq!(text.len(), width as usize * 3);
            eprintln!(
                "display fanout={width} bytes={} steps={steps} frames={frames}",
                text.len()
            );
        }
    }
}
