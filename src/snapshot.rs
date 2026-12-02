use std::io::{self, Read, Write};

pub(crate) const CORTEX_MAGIC: &[u8; 9] = b"PENVTHMB\x01";
pub(crate) const CORTEX_STM32L0_MAGIC: &[u8; 9] = b"PENVTHMB\x02";

pub(crate) fn cortex_version(header: &[u8]) -> Option<u8> {
    let &[version @ 1..=2, ..] = header.strip_prefix(b"PENVTHMB")? else { return None };
    Some(version)
}
pub(crate) const ARM64_MAGIC: &[u8; 9] = b"PENVAA64\x0c";
pub(crate) const ARM32_MAGIC: &[u8; 9] = b"PENVARM3\x1c";
pub(crate) const VEER_MAGIC: &[u8; 9] = b"PENVVEER\x02";
pub(crate) const IBEX_MAGIC: &[u8; 9] = b"PENVIBEX\x01";
pub(crate) const RV32_MMU_MAGIC: &[u8; 9] = b"PENVR32M\x01";
pub(crate) const RV64_MAGIC: &[u8; 9] = b"PENVRV64\x0b";

pub(crate) fn veer_version(header: &[u8]) -> Option<u8> {
    let &[version @ 1..=2, ..] = header.strip_prefix(b"PENVVEER")? else { return None };
    Some(version)
}

pub(crate) fn rv64_version(header: &[u8]) -> Option<u8> {
    let &[version @ 1..=11, ..] = header.strip_prefix(b"PENVRV64")? else { return None };
    Some(version)
}

pub(crate) fn arm64_version(header: &[u8]) -> Option<u8> {
    let &[version @ 1..=12, ..] = header.strip_prefix(b"PENVAA64")? else { return None };
    Some(version)
}

pub(crate) fn arm32_version(header: &[u8]) -> Option<u8> {
    let &[version @ 1..=28, ..] = header.strip_prefix(b"PENVARM3")? else { return None };
    Some(version)
}

pub(crate) fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(crate) fn write_words(output: &mut impl Write, words: &[u64]) -> io::Result<()> {
    for word in words {
        output.write_all(&word.to_le_bytes())?;
    }
    Ok(())
}

pub(crate) fn read_words<const N: usize>(input: &mut impl Read) -> io::Result<[u64; N]> {
    let mut words = [0; N];
    for word in &mut words {
        let mut bytes = [0; 8];
        input.read_exact(&mut bytes)?;
        *word = u64::from_le_bytes(bytes);
    }
    Ok(words)
}

pub(crate) fn read_bool(value: u64) -> io::Result<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid("invalid snapshot boolean")),
    }
}

pub(crate) fn write_text(output: &mut impl Write, text: &str) -> io::Result<()> {
    if text.len() > 64 * 1024 {
        return Err(invalid("snapshot text exceeds size limit"));
    }
    write_words(output, &[text.len() as u64])?;
    output.write_all(text.as_bytes())
}

pub(crate) fn read_text(input: &mut impl Read) -> io::Result<String> {
    let [size] = read_words(input)?;
    if size > 64 * 1024 {
        return Err(invalid("snapshot text exceeds size limit"));
    }
    let mut data = vec![0; size as usize];
    input.read_exact(&mut data)?;
    String::from_utf8(data).map_err(io::Error::other)
}

pub(crate) trait DeviceState: Sized {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()>;
    fn load_state(input: &mut impl Read) -> io::Result<Self>;
}

macro_rules! device_state {
    ($type:ident { $(@default($default:ident))? $($field:ident),+ $(,)? }) => {
        impl $crate::snapshot::DeviceState for $type {
            fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
                $( $crate::snapshot::DeviceState::save_state(&self.$field, output)?; )+
                Ok(())
            }

            fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
                Ok(Self {
                    $($default: Default::default(),)?
                    $($field: $crate::snapshot::DeviceState::load_state(input)?),+
                })
            }
        }
    };
}
pub(crate) use device_state;

macro_rules! scalar_state {
    ($($type:ty),+) => {
        $(impl DeviceState for $type {
            fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
                output.write_all(&self.to_le_bytes())
            }

            fn load_state(input: &mut impl Read) -> io::Result<Self> {
                let mut bytes = [0; std::mem::size_of::<Self>()];
                input.read_exact(&mut bytes)?;
                Ok(Self::from_le_bytes(bytes))
            }
        })+
    };
}
scalar_state!(u8, u16, u32, u64, u128, i8, i16, i32);

impl DeviceState for f64 {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.to_bits().save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        u64::load_state(input).map(Self::from_bits)
    }
}

impl DeviceState for bool {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        u8::from(*self).save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        read_bool(u64::from(u8::load_state(input)?))
    }
}

impl DeviceState for usize {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        (*self as u64).save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        Self::try_from(u64::load_state(input)?).map_err(io::Error::other)
    }
}

impl DeviceState for String {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        write_text(output, self)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        read_text(input)
    }
}

impl<T: DeviceState> DeviceState for Option<T> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.is_some().save_state(output)?;
        if let Some(value) = self {
            value.save_state(output)?;
        }
        Ok(())
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        bool::load_state(input)?.then(|| T::load_state(input)).transpose()
    }
}

impl<T: DeviceState> DeviceState for Box<T> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        (**self).save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        T::load_state(input).map(Box::new)
    }
}

fn read_collection_len(input: &mut impl Read) -> io::Result<usize> {
    let count = usize::load_state(input)?;
    if count > 1_000_000 {
        return Err(invalid("snapshot device collection exceeds size limit"));
    }
    Ok(count)
}

impl<T: DeviceState> DeviceState for Vec<T> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.len().save_state(output)?;
        for value in self {
            value.save_state(output)?;
        }
        Ok(())
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        let count = read_collection_len(input)?;
        let mut values = Self::new();
        for _ in 0..count {
            values.push(T::load_state(input)?);
        }
        Ok(values)
    }
}

impl<T: DeviceState, const N: usize> DeviceState for [T; N] {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        for value in self {
            value.save_state(output)?;
        }
        Ok(())
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        let values = (0..N).map(|_| T::load_state(input)).collect::<io::Result<Vec<_>>>()?;
        values.try_into().map_err(|_| invalid("invalid snapshot array length"))
    }
}

impl<T: DeviceState> DeviceState for std::collections::VecDeque<T> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.len().save_state(output)?;
        for value in self {
            value.save_state(output)?;
        }
        Ok(())
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        Vec::load_state(input).map(Self::from)
    }
}

impl<K: DeviceState + Ord, V: DeviceState> DeviceState for std::collections::BTreeMap<K, V> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.len().save_state(output)?;
        for (key, value) in self {
            key.save_state(output)?;
            value.save_state(output)?;
        }
        Ok(())
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        let count = read_collection_len(input)?;
        let mut values = Self::new();
        for _ in 0..count {
            if values.insert(K::load_state(input)?, V::load_state(input)?).is_some() {
                return Err(invalid("duplicate snapshot device map key"));
            }
        }
        Ok(values)
    }
}

impl<A: DeviceState, B: DeviceState> DeviceState for (A, B) {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.0.save_state(output)?;
        self.1.save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        Ok((A::load_state(input)?, B::load_state(input)?))
    }
}

impl<A: DeviceState, B: DeviceState, C: DeviceState> DeviceState for (A, B, C) {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.0.save_state(output)?;
        self.1.save_state(output)?;
        self.2.save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        Ok((A::load_state(input)?, B::load_state(input)?, C::load_state(input)?))
    }
}

impl<T: DeviceState> DeviceState for std::ops::Range<T> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        self.start.save_state(output)?;
        self.end.save_state(output)
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        Ok(T::load_state(input)?..T::load_state(input)?)
    }
}

macro_rules! enum_state {
    ($type:ident { $($variant:ident = $tag:literal),+ $(,)? }) => {
        impl $crate::snapshot::DeviceState for $type {
            fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
                let tag: u8 = match self { $(Self::$variant => $tag),+ };
                $crate::snapshot::DeviceState::save_state(&tag, output)
            }

            fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
                match <u8 as $crate::snapshot::DeviceState>::load_state(input)? {
                    $($tag => Ok(Self::$variant),)+
                    _ => Err($crate::snapshot::invalid("invalid snapshot enum tag")),
                }
            }
        }
    };
}
pub(crate) use enum_state;

impl<T: DeviceState + Ord + std::hash::Hash> DeviceState for std::collections::HashSet<T> {
    fn save_state(&self, output: &mut impl Write) -> io::Result<()> {
        let mut entries = self.iter().collect::<Vec<_>>();
        entries.sort_unstable();
        entries.len().save_state(output)?;
        for entry in entries {
            entry.save_state(output)?;
        }
        Ok(())
    }

    fn load_state(input: &mut impl Read) -> io::Result<Self> {
        let mut values = Self::new();
        for _ in 0..read_collection_len(input)? {
            if !values.insert(T::load_state(input)?) {
                return Err(invalid("duplicate snapshot set entry"));
            }
        }
        Ok(values)
    }
}
