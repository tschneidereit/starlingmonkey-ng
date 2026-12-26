// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! HPACK, the header compression of HTTP/2.
//! See <https://www.rfc-editor.org/rfc/rfc7541>.

use std::collections::VecDeque;

/// The static table.
const STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// The default maximum size of the dynamic table, `SETTINGS_HEADER_TABLE_SIZE`'s initial value.
pub const DEFAULT_TABLE_SIZE: usize = 4096;

/// The size of an entry of the dynamic table beyond the lengths of its name and value.
const ENTRY_OVERHEAD: usize = 32;

/// The longest name or value a header block can have, as in nghttp2.
const MAX_STRING: usize = 65536;

/// The length of the Huffman code of each byte, and of the end-of-string symbol. The code is
/// canonical, so the lengths determine it.
const CODE_LENGTHS: [u8; SYMBOLS] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, //
    28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, //
    10, 10, 8, 11, 8, 6, 6, 6, 5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, //
    15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, //
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, //
    6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5, 6, 7, 6, 5, 5, 6, 7, 7, //
    7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23, //
    23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, //
    22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, //
    23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, //
    26, 26, 26, 27, 27, 26, 24, 25, 19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, //
    28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23, //
    26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26, 30,
];

/// The number of symbols of the Huffman code: the bytes and the end of the string.
const SYMBOLS: usize = 257;

/// The symbol of the end of the string.
const END_OF_STRING: u16 = 256;

/// The length of the longest code.
const MAX_CODE_LENGTH: usize = 30;

/// The number of bits [`Huffman::short`] looks up at once.
const SHORT_BITS: usize = 8;

/// The tables of the Huffman code.
struct Huffman {
    /// The code of each symbol.
    codes: [u32; SYMBOLS],
    /// The symbols in the order of their codes.
    symbols: [u16; SYMBOLS],
    /// The first code of each length.
    first: [u32; MAX_CODE_LENGTH + 1],
    /// The number of codes of each length.
    count: [u32; MAX_CODE_LENGTH + 1],
    /// The index in `symbols` of the first code of each length.
    index: [u32; MAX_CODE_LENGTH + 1],
    /// The symbol and the length of the code that each sequence of [`SHORT_BITS`] bits starts
    /// with, or a length of 0 if the code is longer.
    short: [(u8, u8); 1 << SHORT_BITS],
}

static HUFFMAN: Huffman = Huffman::new();

impl Huffman {
    const fn new() -> Huffman {
        let mut tables = Huffman {
            codes: [0; SYMBOLS],
            symbols: [0; SYMBOLS],
            first: [0; MAX_CODE_LENGTH + 1],
            count: [0; MAX_CODE_LENGTH + 1],
            index: [0; MAX_CODE_LENGTH + 1],
            short: [(0, 0); 1 << SHORT_BITS],
        };
        let mut code = 0;
        let mut next = 0;
        let mut length = 1;
        while length <= MAX_CODE_LENGTH {
            code <<= 1;
            tables.first[length] = code;
            tables.index[length] = next as u32;
            let mut symbol = 0;
            while symbol < SYMBOLS {
                if CODE_LENGTHS[symbol] as usize == length {
                    tables.codes[symbol] = code;
                    tables.symbols[next] = symbol as u16;
                    if length <= SHORT_BITS {
                        let unused = SHORT_BITS - length;
                        let mut rest = 0;
                        while rest < 1 << unused {
                            let entry = (code as usize) << unused | rest;
                            tables.short[entry] = (symbol as u8, length as u8);
                            rest += 1;
                        }
                    }
                    code += 1;
                    next += 1;
                }
                symbol += 1;
            }
            tables.count[length] = code - tables.first[length];
            length += 1;
        }
        tables
    }

    /// The length of `bytes` in the code.
    fn encoded_length(bytes: &[u8]) -> usize {
        let bits: usize = bytes
            .iter()
            .map(|&byte| CODE_LENGTHS[usize::from(byte)] as usize)
            .sum();
        bits.div_ceil(8)
    }

    /// Append `bytes` in the code to `out`.
    fn encode(&self, bytes: &[u8], out: &mut Vec<u8>) {
        let mut buffer = 0u64;
        let mut bits = 0;
        for &byte in bytes {
            let length = u32::from(CODE_LENGTHS[usize::from(byte)]);
            buffer = buffer << length | u64::from(self.codes[usize::from(byte)]);
            bits += length;
            while bits >= 8 {
                bits -= 8;
                out.push((buffer >> bits) as u8);
            }
        }
        if bits > 0 {
            // The padding is the start of the end-of-string code, which consists of ones.
            out.push((buffer << (8 - bits)) as u8 | (0xff >> bits));
        }
    }

    /// Append the bytes that `encoded` encodes to `out`.
    fn decode(&self, encoded: &[u8], out: &mut Vec<u8>) -> Result<(), HpackError> {
        // The shortest code has 5 bits.
        out.try_reserve(encoded.len() * 8 / 5)
            .map_err(|_| HpackError)?;
        let mut buffer = 0u64;
        let mut bits = 0;
        let mut input = encoded.iter();
        loop {
            while bits <= 56 {
                let Some(&byte) = input.next() else {
                    break;
                };
                buffer = buffer << 8 | u64::from(byte);
                bits += 8;
            }
            if bits >= SHORT_BITS {
                let (symbol, length) = self.short[(buffer >> (bits - SHORT_BITS)) as usize & 0xff];
                if length > 0 {
                    out.push(symbol);
                    bits -= usize::from(length);
                    continue;
                }
            }
            let mut found = None;
            for length in 1..=bits.min(MAX_CODE_LENGTH) {
                let code = (buffer >> (bits - length)) as u32 & ((1u64 << length) - 1) as u32;
                let offset = code.wrapping_sub(self.first[length]);
                if offset < self.count[length] {
                    found = Some((self.symbols[(self.index[length] + offset) as usize], length));
                    break;
                }
            }
            match found {
                Some((END_OF_STRING, _)) => return Err(HpackError),
                Some((symbol, length)) => {
                    out.push(symbol as u8);
                    bits -= length;
                }
                // What is left is the padding: fewer than 8 bits, all ones.
                None if bits < 8 && buffer & ((1 << bits) - 1) == (1 << bits) - 1 => {
                    return Ok(());
                }
                None => return Err(HpackError),
            }
        }
    }
}

/// A header block that can't be decoded, or whose decoding ran out of memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HpackError;

/// An entry of the dynamic table: the name and the value in one allocation.
struct Entry {
    bytes: Box<[u8]>,
    name_length: usize,
}

impl Entry {
    fn name(&self) -> &[u8] {
        &self.bytes[..self.name_length]
    }

    fn value(&self) -> &[u8] {
        &self.bytes[self.name_length..]
    }

    fn size(&self) -> usize {
        self.bytes.len() + ENTRY_OVERHEAD
    }
}

/// The dynamic table of an encoder or a decoder.
struct DynamicTable {
    /// The entries, the newest first.
    entries: VecDeque<Entry>,
    size: usize,
    max_size: usize,
}

impl DynamicTable {
    fn new(max_size: usize) -> Self {
        DynamicTable {
            entries: VecDeque::new(),
            size: 0,
            max_size,
        }
    }

    /// Drop the oldest entries until the table's size is at most `size`.
    fn shrink_to(&mut self, size: usize) {
        while self.size > size {
            match self.entries.pop_back() {
                Some(entry) => self.size -= entry.size(),
                None => self.size = 0,
            }
        }
    }

    fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
        self.shrink_to(max_size);
    }

    /// Add an entry. An entry larger than the table empties it.
    fn insert(&mut self, name: &[u8], value: &[u8]) -> Result<(), HpackError> {
        let size = name.len() + value.len() + ENTRY_OVERHEAD;
        if size > self.max_size {
            self.shrink_to(0);
            return Ok(());
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(name.len() + value.len())
            .map_err(|_| HpackError)?;
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(value);
        self.shrink_to(self.max_size - size);
        self.entries.try_reserve(1).map_err(|_| HpackError)?;
        self.entries.push_front(Entry {
            bytes: bytes.into_boxed_slice(),
            name_length: name.len(),
        });
        self.size += size;
        Ok(())
    }

    /// The name and the value at `index` in the static table followed by this table, counted
    /// from 1.
    fn get(&self, index: usize) -> Option<(&[u8], &[u8])> {
        let index = index.checked_sub(1)?;
        match STATIC_TABLE.get(index) {
            Some((name, value)) => Some((name.as_bytes(), value.as_bytes())),
            None => self
                .entries
                .get(index - STATIC_TABLE.len())
                .map(|entry| (entry.name(), entry.value())),
        }
    }

    /// The index of an entry with `name` and `value`, and `true`, or of one with `name`, and
    /// `false`.
    fn find(&self, name: &[u8], value: &[u8]) -> Option<(usize, bool)> {
        let mut named = None;
        for (index, (entry_name, entry_value)) in STATIC_TABLE.iter().enumerate() {
            if entry_name.as_bytes() == name {
                if entry_value.as_bytes() == value {
                    return Some((index + 1, true));
                }
                named = named.or(Some((index + 1, false)));
            }
        }
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.name() == name {
                let index = STATIC_TABLE.len() + index + 1;
                if entry.value() == value {
                    return Some((index, true));
                }
                named = named.or(Some((index, false)));
            }
        }
        named
    }
}

/// The decoder of the header blocks that a peer sends.
pub struct Decoder {
    table: DynamicTable,
    /// The largest table size that the peer can select.
    limit: usize,
    /// Set if the next block has to select a table size of at most this, since `limit` became
    /// smaller than the size in use.
    required_size: Option<usize>,
    /// The buffers of Huffman-coded strings.
    name: Vec<u8>,
    value: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            table: DynamicTable::new(DEFAULT_TABLE_SIZE),
            limit: DEFAULT_TABLE_SIZE,
            required_size: None,
            name: Vec::new(),
            value: Vec::new(),
        }
    }
}

/// Read an integer whose first byte has `prefix` bits of it from the start of `block`, which is
/// advanced past it.
fn read_integer(block: &mut &[u8], prefix: u32) -> Result<usize, HpackError> {
    let (&first, mut rest) = block.split_first().ok_or(HpackError)?;
    let mask = (1u32 << prefix) - 1;
    let mut value = u32::from(first) & mask;
    if value == mask {
        let mut shift = 0;
        loop {
            let (&byte, tail) = rest.split_first().ok_or(HpackError)?;
            rest = tail;
            let part = u32::from(byte & 0x7f);
            // No integer of a header block needs more than 28 bits.
            if shift > 21 {
                return Err(HpackError);
            }
            value += part << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
        }
    }
    *block = rest;
    Ok(value as usize)
}

/// Read a string from the start of `block`, which is advanced past it. `buffer` holds the string if
/// it is Huffman-coded.
fn read_string<'a, 'b: 'a>(
    block: &mut &'b [u8],
    buffer: &'a mut Vec<u8>,
) -> Result<&'a [u8], HpackError> {
    let huffman = block.first().ok_or(HpackError)? & 0x80 != 0;
    let length = read_integer(block, 7)?;
    if length > block.len() || length > MAX_STRING {
        return Err(HpackError);
    }
    let (encoded, rest) = block.split_at(length);
    *block = rest;
    if !huffman {
        return Ok(encoded);
    }
    buffer.clear();
    HUFFMAN.decode(encoded, buffer)?;
    if buffer.len() > MAX_STRING {
        return Err(HpackError);
    }
    Ok(buffer)
}

impl Decoder {
    /// Apply an acknowledged `SETTINGS_HEADER_TABLE_SIZE`.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
        if self.table.max_size > limit {
            self.required_size = Some(limit);
            self.table.set_max_size(limit);
        }
    }

    /// The size of the dynamic table.
    pub fn table_size(&self) -> usize {
        self.table.size
    }

    /// Decode `block`, and call `emit` with the name and the value of each header, and whether the
    /// peer marked it as never to be indexed.
    pub fn decode(
        &mut self,
        mut block: &[u8],
        mut emit: impl FnMut(&[u8], &[u8], bool),
    ) -> Result<(), HpackError> {
        let mut size_allowed = true;
        while let Some(&first) = block.first() {
            if first & 0xe0 == 0x20 {
                let size = read_integer(&mut block, 5)?;
                if !size_allowed || size > self.limit {
                    return Err(HpackError);
                }
                if self.required_size.is_some_and(|required| size <= required) {
                    self.required_size = None;
                }
                self.table.set_max_size(size);
                continue;
            }
            size_allowed = false;
            if self.required_size.is_some() {
                return Err(HpackError);
            }
            if first & 0x80 != 0 {
                let index = read_integer(&mut block, 7)?;
                let (name, value) = self.table.get(index).ok_or(HpackError)?;
                emit(name, value, false);
                continue;
            }
            let indexed = first & 0x40 != 0;
            let index = read_integer(&mut block, if indexed { 6 } else { 4 })?;
            let name = if index == 0 {
                read_string(&mut block, &mut self.name)?
            } else {
                let (name, _) = self.table.get(index).ok_or(HpackError)?;
                self.name.clear();
                js::typedarray::try_append(&mut self.name, name).map_err(|_| HpackError)?;
                &self.name
            };
            let value = read_string(&mut block, &mut self.value)?;
            emit(name, value, first & 0xf0 == 0x10);
            if indexed {
                self.table.insert(name, value)?;
            }
        }
        Ok(())
    }
}

/// The encoder of the header blocks sent to a peer.
pub struct Encoder {
    table: DynamicTable,
    /// The largest table size to use, whatever the peer allows.
    limit: usize,
    /// Set if the next block has to announce the table size: the smallest size since the last
    /// block.
    smallest_size: Option<usize>,
}

/// Append an integer to `out` whose first byte has the bits `first` above `prefix` bits of it.
fn write_integer(out: &mut Vec<u8>, first: u8, prefix: u32, value: usize) {
    let mask = (1usize << prefix) - 1;
    if value < mask {
        out.push(first | value as u8);
        return;
    }
    out.push(first | mask as u8);
    let mut rest = value - mask;
    while rest >= 0x80 {
        out.push(rest as u8 | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
}

/// Append a string to `out`, Huffman-coded if that is shorter.
fn write_string(out: &mut Vec<u8>, bytes: &[u8]) {
    let encoded = Huffman::encoded_length(bytes);
    if encoded < bytes.len() {
        write_integer(out, 0x80, 7, encoded);
        HUFFMAN.encode(bytes, out);
    } else {
        write_integer(out, 0, 7, bytes.len());
        out.extend_from_slice(bytes);
    }
}

/// How a header that isn't in the table is encoded.
#[derive(Clone, Copy, PartialEq)]
enum Indexing {
    /// Added to the table.
    Added,
    /// Not added to the table.
    Omitted,
    /// Not added to the table, neither by this peer nor by one that forwards it.
    Never,
}

impl Encoder {
    /// An encoder whose table has at most `limit` bytes.
    pub fn new(limit: usize) -> Self {
        Encoder {
            table: DynamicTable::new(DEFAULT_TABLE_SIZE.min(limit)),
            limit,
            smallest_size: (limit < DEFAULT_TABLE_SIZE).then_some(limit),
        }
    }

    /// Apply the peer's `SETTINGS_HEADER_TABLE_SIZE`.
    pub fn set_peer_limit(&mut self, limit: usize) {
        let size = limit.min(self.limit);
        self.table.set_max_size(size);
        self.smallest_size = Some(self.smallest_size.map_or(size, |old| old.min(size)));
    }

    /// The size of the dynamic table.
    pub fn table_size(&self) -> usize {
        self.table.size
    }

    /// Start a header block in `out`: announce changes of the table size.
    pub fn start(&mut self, out: &mut Vec<u8>) {
        if let Some(smallest) = self.smallest_size.take() {
            self.table.shrink_to(smallest);
            if smallest < self.table.max_size {
                write_integer(out, 0x20, 5, smallest);
            }
            write_integer(out, 0x20, 5, self.table.max_size);
        }
    }

    /// Append a header to a header block. `sensitive` headers are marked as never to be indexed, and
    /// so are credentials and short cookies, whose values could be guessed from the sizes of blocks.
    pub fn encode(&mut self, name: &[u8], value: &[u8], sensitive: bool, out: &mut Vec<u8>) {
        let guessable = name == b"authorization" || (name == b"cookie" && value.len() < 20);
        let size = name.len() + value.len() + ENTRY_OVERHEAD;
        let indexing = if sensitive || guessable {
            Indexing::Never
        } else if matches!(
            name,
            b":path"
                | b"age"
                | b"content-length"
                | b"etag"
                | b"if-modified-since"
                | b"if-none-match"
                | b"location"
                | b"set-cookie"
        ) || size > self.table.max_size / 4 * 3
        {
            Indexing::Omitted
        } else {
            Indexing::Added
        };
        let index = match self.table.find(name, value) {
            Some((index, true)) if indexing != Indexing::Never => {
                return write_integer(out, 0x80, 7, index);
            }
            Some((index, _)) => index,
            None => 0,
        };
        match indexing {
            Indexing::Added => write_integer(out, 0x40, 6, index),
            Indexing::Omitted => write_integer(out, 0, 4, index),
            Indexing::Never => write_integer(out, 0x10, 4, index),
        }
        if index == 0 {
            write_string(out, name);
        }
        write_string(out, value);
        // If allocating the entry fails, the peer's table would differ, so the table is emptied on
        // both sides.
        if indexing == Indexing::Added && self.table.insert(name, value).is_err() {
            self.table.shrink_to(0);
            self.smallest_size = Some(0);
        }
    }
}
