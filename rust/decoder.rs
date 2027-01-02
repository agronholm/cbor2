use crate::_cbor2::{BREAK_MARKER, SYS_MAXSIZE, UNDEFINED};
use crate::decoder::DecoderResult::{
    BeginFrame, CompleteFrame, ContinueFrame, Shareable, SharedReference, StringNamespace,
    StringReference, StringValue, Value,
};
#[cfg(not(Py_3_15))]
use crate::types::FrozenDict;
use crate::types::{
    CBORDecodeEOF, CBORDecodeError, CBORSimpleValue, CBORTag, DECIMAL_TYPE, FRACTION_TYPE,
    IPV4ADDRESS_TYPE, IPV4INTERFACE_TYPE, IPV4NETWORK_TYPE, IPV6ADDRESS_TYPE, IPV6INTERFACE_TYPE,
    IPV6NETWORK_TYPE, UUID_TYPE,
};
use crate::utils::{PyImportable, create_exc_from, raise_exc_from};
use half::f16;
use pyo3::exceptions::{PyException, PyLookupError, PyTypeError, PyValueError};
use pyo3::prelude::*;
#[cfg(Py_3_15)]
use pyo3::types::PyFrozenDict;
use pyo3::types::{
    PyBytes, PyCFunction, PyComplex, PyDict, PyFrozenSet, PyInt, PyList, PyListMethods, PyMapping,
    PySet, PyString, PyTuple,
};
use pyo3::{IntoPyObjectExt, Py, PyAny, PyErrArguments, intern, pyclass};
use std::fmt::{Display, Formatter};
use std::io::Write;
use std::mem::replace;

const IMMUTABLE_ATTR: &str = "_cbor2_immutable";
const NAME_ATTR: &str = "_cbor2_name";
const SEEK_CUR: u8 = 1;

static DATE_FROMISOFORMAT: PyImportable = PyImportable::new("datetime", "date.fromisoformat");
static DATE_FROMORDINAL: PyImportable = PyImportable::new("datetime", "date.fromordinal");
static DATETIME_FROMISOFORMAT: PyImportable =
    PyImportable::new("datetime", "datetime.fromisoformat");
static DATETIME_FROMTIMESTAMP: PyImportable =
    PyImportable::new("datetime", "datetime.fromtimestamp");
static EMAIL_PARSER: PyImportable = PyImportable::new("email.parser", "Parser");
static INT_FROMBYTES: PyImportable = PyImportable::new("builtins", "int.from_bytes");
static IPADDRESS_FUNC: PyImportable = PyImportable::new("ipaddress", "ip_address");
static IPNETWORK_FUNC: PyImportable = PyImportable::new("ipaddress", "ip_network");
static IPINTERFACE_FUNC: PyImportable = PyImportable::new("ipaddress", "ip_interface");
static RE_COMPILE: PyImportable = PyImportable::new("re", "compile");
static UTC: PyImportable = PyImportable::new("datetime", "timezone.utc");

enum DecoderResult<'a> {
    BeginFrame(
        Box<DecoderCallback<'a>>,
        bool,
        Option<Bound<'a, PyAny>>,
        DisplayName<'a>,
        // True only for an indefinite-length array or map, the sole frames a break stop code may
        // terminate. Every other frame rejects the break marker if it arrives as a data item.
        bool,
    ),
    ContinueFrame(bool),
    CompleteFrame(Bound<'a, PyAny>),
    Value(Bound<'a, PyAny>),
    StringValue(Bound<'a, PyAny>, usize),
    StringNamespace,
    StringReference(usize),
    Shareable,
    SharedReference(usize),
}

enum DisplayName<'a> {
    String(&'static str),
    SemanticTag(u64),
    PythonName(Bound<'a, PyAny>),
}

impl<'a> Display for DisplayName<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DisplayName::String(s) => f.write_str(s),
            DisplayName::SemanticTag(tagnum) => write!(f, "semantic tag {}", tagnum),
            DisplayName::PythonName(obj) => write!(f, "{}", obj),
        }
    }
}

type DecoderCallback<'py> =
    dyn 'py + FnMut(Bound<'py, PyAny>, bool) -> PyResult<DecoderResult<'py>>;

struct StackFrame<'py> {
    immutable: bool,
    kind: FrameKind<'py>,
    shareable_index: Option<usize>,
    typename: DisplayName<'py>,
    accepts_break: bool,
    // Depth of the deepest value delivered to this frame so far
    max_child_depth: usize,
}

enum FrameKind<'py> {
    Array(ArrayFrame<'py>),
    Map(MapFrame<'py>),
    // Semantic tags and sets, which receive a single value
    Callback(Box<DecoderCallback<'py>>),
    StringNamespace,
    Shareable,
}

enum ContainerStart<'py> {
    // An empty container, which needs no frame
    Empty(Bound<'py, PyAny>),
    // The kind of the frame, the container to register for shared references, and whether the
    // container has an indefinite length
    Frame(FrameKind<'py>, Option<Bound<'py, PyAny>>, bool),
}

/// The result of adding an item to an array or a map.
///
/// The error is boxed to keep this small enough to be returned in registers, as moving larger
/// results around turned out to be surprisingly slow in the decoder's main loop.
type AddItemResult<'py> = Result<AddedItem<'py>, Box<PyErr>>;

enum AddedItem<'py> {
    // More items are expected; the flag tells whether the next one must be immutable
    Continue(bool),
    Complete(Bound<'py, PyAny>),
}

struct ArrayFrame<'py> {
    items: ArrayItems<'py>,
    // None for an indefinite-length array
    length: Option<usize>,
}

enum ArrayItems<'py> {
    List(Bound<'py, PyList>),
    Tuple(Vec<Bound<'py, PyAny>>),
}

impl<'py> ArrayFrame<'py> {
    fn add_item(
        &mut self,
        py: Python<'py>,
        item: Bound<'py, PyAny>,
        break_marker: &Bound<'py, PyAny>,
    ) -> AddItemResult<'py> {
        if self.length.is_none() && item.is(break_marker) {
            return Ok(AddedItem::Complete(self.finish(py)?));
        }

        let count = match &mut self.items {
            ArrayItems::List(list) => {
                list.append(item)?;
                list.len()
            }
            ArrayItems::Tuple(items) => {
                items.push(item);
                items.len()
            }
        };
        if self.length == Some(count) {
            Ok(AddedItem::Complete(self.finish(py)?))
        } else {
            Ok(AddedItem::Continue(false))
        }
    }

    fn finish(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        match replace(&mut self.items, ArrayItems::Tuple(Vec::new())) {
            ArrayItems::List(list) => Ok(list.into_any()),
            ArrayItems::Tuple(items) => Ok(PyTuple::new(py, items)?.into_any()),
        }
    }
}

struct MapFrame<'py> {
    items: MapItems<'py>,
    // None for an indefinite-length map
    length: Option<usize>,
    count: usize,
    // The key of the next value, if one has been decoded
    key: Option<Bound<'py, PyAny>>,
}

enum MapItems<'py> {
    Dict(Bound<'py, PyDict>),
    Frozen {
        items: Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
        // Only used if duplicate keys are not allowed
        seen_keys: Option<Bound<'py, PySet>>,
    },
}

impl<'py> MapFrame<'py> {
    /// Add a key or a value to the map.
    ///
    /// Keys are always immutable, so the next item is required to be immutable after a value.
    fn add_item(
        &mut self,
        py: Python<'py>,
        item: Bound<'py, PyAny>,
        break_marker: &Bound<'py, PyAny>,
        decoder: &CBORDecoder,
    ) -> AddItemResult<'py> {
        if self.length.is_none() && item.is(break_marker) {
            if self.key.is_some() {
                return Err(Box::new(CBORDecodeError::new_err(
                    "missing value for key in indefinite-length map",
                )));
            }
            return Ok(AddedItem::Complete(self.finish(py, decoder)?));
        }

        let Some(key) = self.key.take() else {
            if decoder.strict_hashable_types {
                check_hashable_type(&item, "map key")?;
            }
            self.key = Some(item);
            return Ok(AddedItem::Continue(false));
        };

        match &mut self.items {
            MapItems::Dict(dict) => {
                if !decoder.allow_duplicate_keys && dict.contains(&key)? {
                    return Err(Box::new(duplicate_key_error(&key)));
                }
                dict.set_item(key, item)?;
            }
            MapItems::Frozen { items, seen_keys } => {
                if let Some(seen_keys) = seen_keys {
                    if seen_keys.contains(&key)? {
                        return Err(Box::new(duplicate_key_error(&key)));
                    }
                    seen_keys.add(&key)?;
                }
                items.push((key, item));
            }
        }
        self.count += 1;
        if self.length == Some(self.count) {
            Ok(AddedItem::Complete(self.finish(py, decoder)?))
        } else {
            Ok(AddedItem::Continue(true))
        }
    }

    fn finish(&mut self, py: Python<'py>, decoder: &CBORDecoder) -> PyResult<Bound<'py, PyAny>> {
        let (map, immutable) = match replace(
            &mut self.items,
            MapItems::Frozen {
                items: Vec::new(),
                seen_keys: None,
            },
        ) {
            MapItems::Dict(dict) => (dict.into_any(), false),
            MapItems::Frozen { items, .. } => (create_frozen_dict(py, items)?, true),
        };
        maybe_call_object_hook(py, map, decoder.object_hook.as_ref(), immutable)
    }
}

fn duplicate_key_error(key: &Bound<'_, PyAny>) -> PyErr {
    match describe_value(key) {
        Ok(description) => CBORDecodeError::new_err(format!("Duplicate map key: {description}")),
        Err(e) => e,
    }
}

fn is_scalar(value: &Bound<'_, PyAny>) -> bool {
    value.is_instance_of::<PyString>()
        || value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<PyInt>()
}

/// Describe a decoded value for use in an error message.
///
/// The repr() of a container can be exponentially larger than the input if it contains shared
/// references, so only the type is included for anything but simple values.
fn describe_value(value: &Bound<'_, PyAny>) -> PyResult<String> {
    if is_scalar(value) {
        Ok(value.repr()?.to_string())
    } else {
        Ok(format!("value of type {}", value.get_type().name()?))
    }
}

#[cfg(Py_3_15)]
fn create_frozen_dict<'py>(
    py: Python<'py>,
    items: Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
) -> PyResult<Bound<'py, PyAny>> {
    PyFrozenDict::new(py, items).map(|dict| dict.into_any())
}

#[cfg(not(Py_3_15))]
fn create_frozen_dict<'py>(
    py: Python<'py>,
    items: Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
) -> PyResult<Bound<'py, PyAny>> {
    FrozenDict::from_items(py, items).map(|dict| dict.into_any())
}

fn maybe_call_object_hook<'py>(
    py: Python<'py>,
    map: Bound<'py, PyAny>,
    object_hook: Option<&Py<PyAny>>,
    immutable: bool,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(object_hook) = object_hook {
        object_hook.bind(py).call1((map, immutable))
    } else {
        Ok(map)
    }
}

/// Cache of decoded text strings used as map keys, as the same keys tend to be repeated in many
/// maps. This saves creating, hashing and deallocating a new string object for each of them.
///
/// This is a direct-mapped cache where a new key replaces any existing entry in its slot, so
/// colliding keys from untrusted input can only cause cache misses.
struct MapKeyCache<'py> {
    slots: Vec<Option<(Box<[u8]>, Bound<'py, PyString>)>>,
}

const MAP_KEY_CACHE_SLOTS: usize = 512;
const MAX_CACHED_KEY_LENGTH: usize = 64;
// Bounds the exponent magnitude of a bigfloat (tag 5), and with it the number of decimal digits
// that decoding one may materialize
const MAX_BIGFLOAT_EXPONENT: u64 = 10_000_000;
const LOG10_2: f64 = 0.30102999566398120;
const LOG10_5: f64 = 0.69897000433601886;

impl<'py> MapKeyCache<'py> {
    fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn get_or_decode(&mut self, py: Python<'py>, bytes: &[u8]) -> PyResult<Bound<'py, PyString>> {
        if self.slots.is_empty() {
            self.slots.resize_with(MAP_KEY_CACHE_SLOTS, || None);
        }
        let mix =
            |hash: u64, word: u64| (hash.rotate_left(5) ^ word).wrapping_mul(0xf135_7aea_2e62_a9c5);
        let mut hash: u64 = bytes.len() as u64;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            hash = mix(hash, u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let tail = chunks.remainder();
        if !tail.is_empty() {
            hash = mix(
                hash,
                tail.iter().fold(0, |word, &byte| word << 8 | byte as u64),
            );
        }
        let slot = &mut self.slots[(hash >> 55) as usize % MAP_KEY_CACHE_SLOTS];
        if let Some((cached_bytes, string)) = slot
            && **cached_bytes == *bytes
        {
            return Ok(string.clone());
        }
        let string = PyString::from_bytes(py, bytes)?;
        *slot = Some((bytes.into(), string.clone()));
        Ok(string)
    }
}

/// Decorates a function to be a two-stage decoder.
///
/// :param name: the name displayed in a :exc:`CBORDecodeError` raised by the decoder
///     (e.g. "error decoding thingamajig") where name='thingamajig`)
/// :param immutable: :data:`True` if the item sent to the decoder should be decoded as immutable
#[pyfunction]
#[pyo3(signature = (func=None, /, *, name=None, immutable=false))]
pub fn shareable_decoder<'py>(
    py: Python<'py>,
    func: Option<Py<PyAny>>,
    name: Option<Py<PyString>>,
    immutable: bool,
) -> PyResult<Bound<'py, PyAny>> {
    match func {
        None => PyCFunction::new_closure(
            py,
            None,
            None,
            move |args: &Bound<'_, PyTuple>,
                  _kwargs: Option<&Bound<'_, PyDict>>|
                  -> PyResult<Py<PyAny>> {
                let py = args.py();
                let func = args.get_item(0)?;
                let name = name.as_ref().map(|x| x.clone_ref(py));
                shareable_decoder(py, Some(func.unbind()), name, immutable).map(Bound::unbind)
            },
        )
        .map(|f| f.into_any()),
        Some(func) => {
            let bound_func = func.bind(py);
            if !bound_func.is_callable() {
                return Err(PyTypeError::new_err(format!("{func} is not callable")));
            }
            bound_func.setattr(intern!(py, NAME_ATTR), name)?;
            bound_func.setattr(intern!(py, IMMUTABLE_ATTR), immutable)?;
            Ok(bound_func.clone().into_any())
        }
    }
}

fn require_tuple<'py>(value: Bound<'py, PyAny>, length: usize) -> PyResult<Bound<'py, PyTuple>> {
    let array: Bound<'py, PyTuple> = value
        .cast_into()
        .map_err(|_| PyTypeError::new_err("input value must be an array"))?;
    if array.len() != length {
        return Err(PyValueError::new_err(format!(
            "expected an array with exactly {length} elements"
        )));
    }
    Ok(array)
}

fn require_array(value: Bound<'_, PyAny>) -> PyResult<Bound<'_, PyTuple>> {
    let value_type = value.get_type();
    value.cast_into().map_err(|_| {
        CBORDecodeError::new_err(format!("input value must be an array, not {value_type}"))
    })
}

fn check_hashable_type(value: &Bound<'_, PyAny>, description: &str) -> PyResult<()> {
    // Only str and bytes have randomized hashes, so any other type (including subclasses with a
    // custom __hash__) could be used to force hash collisions
    if value.is_exact_instance_of::<PyString>() || value.is_exact_instance_of::<PyBytes>() {
        Ok(())
    } else {
        Err(CBORDecodeError::new_err(format!(
            "{description} must be a text string or byte string, not {}",
            value.get_type().name()?
        )))
    }
}

fn require_integer<'py>(value: Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyInt>> {
    // Exact check, since bool is a subclass of int
    let value_type = value.get_type();
    value.cast_into_exact().map_err(|_| {
        CBORDecodeError::new_err(format!("{name} must be an integer, not {value_type}"))
    })
}

fn require_bignum_bytes(value: Bound<'_, PyAny>) -> PyResult<Bound<'_, PyBytes>> {
    // Tags 2 and 3 enclose a byte string (RFC 8949 section 3.4.3). int.from_bytes() also
    // accepts any iterable of ints, so without this guard a tag 2/3 wrapping an array (or a map,
    // whose keys get iterated) would be coerced into an integer instead of rejected as malformed.
    let value_type = value.get_type();
    value.cast_into().map_err(|_| {
        CBORDecodeError::new_err(format!(
            "bignum value must be a byte string, not {value_type}"
        ))
    })
}

/// The CBORDecoder class implements a fully featured `CBOR`_ decoder with
/// several extensions for handling shared references, big integers, rational
/// numbers and so on. Typically, the class is not used directly, but the
/// :func:`load` and :func:`loads` functions are called to indirectly construct
/// and use the class.
///
/// When the class is constructed manually, the main entry point is :meth:`decode`.
///
/// :param fp: the file to read from (any file-like object opened for reading in binary mode)
/// :param tag_hook:
///     callable that takes 2 arguments: the decoder instance, and the :class:`.CBORTag`
///     to be decoded. This callback is invoked for any tags for which there is no
///     built-in decoder. The return value is substituted for the :class:`.CBORTag`
///     object in the deserialized output
/// :param object_hook:
///     callable that takes 2 arguments: the decoder instance, and a dictionary. This
///     callback is invoked for each deserialized :class:`dict` object. The return value
///     is substituted for the dict in the deserialized output.
/// :param semantic_decoders:
///     An optional mapping for overriding the decoding for select semantic tags.
///     The value is a mapping of semantic tags (integers) to callables that take
///     the decoder instance as the sole argument.
/// :param str_errors:
///     determines how to handle Unicode decoding errors (see the `Error Handlers`_
///     section in the standard library documentation for details)
/// :param read_size: minimum number of bytes to read at once
///     (ignored if ``fp`` is not seekable)
/// :param max_depth:
///     maximum allowed depth for nested containers
/// :param allow_indefinite:
///     if :data:`False`, raise a :exc:`CBORDecodeError` when encountering an indefinite-length
///     string or container in the input stream
/// :param allow_duplicate_keys:
///     if :data:`False`, raise a :exc:`CBORDecodeError` when a map key that has already been
///     decoded in the same map is encountered
/// :param strict_hashable_types:
///     if :data:`True`, raise a :exc:`CBORDecodeError` when a map key or a set element is
///     anything other than a text string or a byte string (this prevents attackers from crafting
///     maps or sets with colliding hashes as a denial-of-service attack)
/// :param value_sharing:
///     if :data:`False`, raise a :exc:`CBORDecodeError` when encountering a shared reference
///     (tag 29) in the input stream (this prevents attackers from crafting small inputs that
///     expand exponentially as a denial-of-service attack)
///
/// .. _CBOR: https://cbor.io/
#[pyclass(module = "cbor2")]
pub struct CBORDecoder {
    fp: Option<Py<PyAny>>,
    tag_hook: Option<Py<PyAny>>,
    object_hook: Option<Py<PyAny>>,
    semantic_decoders: Option<Py<PyMapping>>,
    str_errors: Option<Py<PyString>>,
    #[pyo3(get)]
    read_size: usize,
    #[pyo3(get)]
    max_depth: usize,
    #[pyo3(get)]
    allow_indefinite: bool,
    #[pyo3(get)]
    allow_duplicate_keys: bool,
    #[pyo3(get)]
    strict_hashable_types: bool,
    #[pyo3(get)]
    value_sharing: bool,

    read_method: Option<Py<PyAny>>,
    buffer: Option<Py<PyBytes>>,
    read_position: usize,
    available_bytes: usize,
    fp_is_seekable: bool,
}

impl CBORDecoder {
    pub fn new_internal(
        py: Python<'_>,
        fp: Option<&Bound<'_, PyAny>>,
        buffer: Option<Bound<PyBytes>>,
        tag_hook: Option<&Bound<'_, PyAny>>,
        object_hook: Option<&Bound<'_, PyAny>>,
        semantic_decoders: Option<&Bound<'_, PyMapping>>,
        str_errors: &str,
        read_size: usize,
        max_depth: usize,
        allow_indefinite: bool,
        allow_duplicate_keys: bool,
        strict_hashable_types: bool,
        value_sharing: bool,
    ) -> PyResult<Self> {
        let available_bytes = if let Some(buffer) = buffer.as_ref() {
            buffer.len()?
        } else {
            0
        };
        let bound_str_errors = PyString::new(py, str_errors);
        let mut this = Self {
            fp: None,
            tag_hook: None,
            object_hook: None,
            str_errors: None,
            read_size,
            max_depth,
            allow_indefinite,
            allow_duplicate_keys,
            strict_hashable_types,
            value_sharing,
            semantic_decoders: semantic_decoders.map(|d| d.clone().unbind()),
            read_method: None,
            buffer: buffer.map(Bound::unbind),
            read_position: 0,
            available_bytes,
            fp_is_seekable: false,
        };
        if let Some(fp) = fp {
            this.set_fp(fp)?
        };
        this.set_tag_hook(tag_hook)?;
        this.set_object_hook(object_hook)?;
        this.set_str_errors(&bound_str_errors)?;
        Ok(this)
    }

    fn read_from_fp<'py>(
        &mut self,
        py: Python<'py>,
        minimum_amount: usize,
    ) -> PyResult<(Bound<'py, PyBytes>, usize)> {
        let read_size: usize = if self.fp_is_seekable {
            self.read_size
        } else {
            1
        };
        let bytes_to_read = minimum_amount.max(read_size);
        let num_read_bytes = if let Some(read) = self.read_method.as_ref() {
            let read = read.bind(py);
            let mut chunk: Bound<PyBytes> = read.call1((bytes_to_read,))?.cast_into()?;
            let mut num_read_bytes = chunk.len()?;
            if num_read_bytes >= minimum_amount {
                return Ok((chunk, num_read_bytes));
            }

            // Raw streams may return fewer bytes than requested before EOF, so keep reading until
            // there's enough data, or an empty read signals the actual end of the stream
            let bytes = PyBytes::new_with_writer(py, minimum_amount.min(65536), |writer| {
                while !chunk.as_bytes().is_empty() {
                    writer.write_all(chunk.as_bytes())?;
                    if num_read_bytes >= minimum_amount {
                        break;
                    }
                    chunk = read
                        .call1((minimum_amount - num_read_bytes,))?
                        .cast_into()?;
                    num_read_bytes += chunk.len()?;
                }
                Ok(())
            })?;
            if num_read_bytes >= minimum_amount {
                return Ok((bytes, num_read_bytes));
            }
            num_read_bytes
        } else {
            0
        };
        Err(CBORDecodeEOF::new_err(format!(
            "premature end of stream (expected to read at least {minimum_amount} \
                 bytes, got {num_read_bytes} instead)"
        )))
    }

    fn read_exact<const N: usize>(&mut self, py: Python<'_>) -> PyResult<[u8; N]> {
        if self.available_bytes == 0 {
            // No buffer
            let (new_bytes, amount_read) = self.read_from_fp(py, N)?;
            self.read_position = N;
            self.available_bytes = amount_read - N;
            self.buffer = Some(new_bytes.unbind());
            Ok(self.buffer.as_ref().unwrap().as_bytes(py)[..N].try_into()?)
        } else if self.available_bytes < N {
            // Combine the remnants of the partial buffer with new data read from the file
            let needed_bytes = N - self.available_bytes;
            let mut concatenated_buffer: Vec<u8> = self.buffer.take().unwrap().extract(py)?;
            if self.read_position > 0 {
                concatenated_buffer.drain(..self.read_position);
            }
            concatenated_buffer.truncate(self.available_bytes);
            let (new_bytes, amount_read) = self.read_from_fp(py, needed_bytes)?;
            concatenated_buffer.extend_from_slice(&new_bytes[..needed_bytes]);
            self.buffer = Some(new_bytes.unbind());
            self.available_bytes = amount_read - needed_bytes;
            self.read_position = needed_bytes;
            Ok(concatenated_buffer
                .try_into()
                .expect("buffer size mismatch"))
        } else {
            // Return a slice from the existing bytes object
            let slice: [u8; N] = self.buffer.as_ref().unwrap().bind(py).as_bytes()
                [self.read_position..self.read_position + N]
                .try_into()?;
            self.available_bytes -= N;
            self.read_position += N;
            Ok(slice)
        }
    }

    /// Read the given number of bytes and pass them to the given function.
    ///
    /// Unlike ``read()``, this avoids copying the bytes when they're already in the buffer.
    #[inline(always)]
    fn read_with<T>(
        &mut self,
        py: Python<'_>,
        amount: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> PyResult<T> {
        if amount > 0 && self.available_bytes >= amount {
            let start = self.read_position;
            self.available_bytes -= amount;
            self.read_position += amount;
            let buffer = self.buffer.as_ref().unwrap().bind(py).as_bytes();
            Ok(f(&buffer[start..start + amount]))
        } else {
            Ok(f(&self.read(py, amount)?))
        }
    }

    fn read_major_and_subtype(&mut self, py: Python<'_>) -> PyResult<(u8, u8)> {
        let initial_byte = self.read_exact::<1>(py)?[0];
        let major_type = initial_byte >> 5;
        let subtype = initial_byte & 31;
        Ok((major_type, subtype))
    }

    fn decode_length_finite(&mut self, py: Python<'_>, subtype: u8) -> PyResult<u64> {
        match self.decode_length(py, subtype)? {
            Some(length) => Ok(length),
            None => Err(CBORDecodeError::new_err(
                "indefinite length not allowed here",
            )),
        }
    }

    /// Like [`decode_length`], but converts `Some(u64)` to `Some(usize)`, returning
    /// a [`CBORDecodeError`] if the value exceeds the platform's address space.
    fn decode_length_as_usize(&mut self, py: Python<'_>, subtype: u8) -> PyResult<Option<usize>> {
        match self.decode_length(py, subtype)? {
            Some(length) => usize::try_from(length).map(Some).map_err(|_| {
                CBORDecodeError::new_err(format!(
                    "huge item length {length} exceeds the system address space"
                ))
            }),
            None => Ok(None),
        }
    }

    //
    // Decoders for major tags (0-7)
    //

    /// Decode the length of the next item.
    ///
    /// This is a low-level operation that may be needed by custom decoder callbacks.
    ///
    /// :param subtype:
    /// :return: the length of the item, or :data:`None` to indicate an indefinite-length item
    fn decode_length(&mut self, py: Python<'_>, subtype: u8) -> PyResult<Option<u64>> {
        let length = match subtype {
            ..24 => Some(subtype as u64),
            24 => Some(self.read_exact::<1>(py)?[0] as u64),
            25 => Some(u16::from_be_bytes(self.read_exact(py)?) as u64),
            26 => Some(u32::from_be_bytes(self.read_exact(py)?) as u64),
            27 => Some(u64::from_be_bytes(self.read_exact(py)?)),
            31 => {
                if !self.allow_indefinite {
                    return Err(CBORDecodeError::new_err(
                        "encountered indefinite length but it has been disabled",
                    ));
                }
                None
            }
            _ => {
                return Err(CBORDecodeError::new_err(format!(
                    "unknown unsigned integer subtype 0x{subtype:x}"
                )));
            }
        };
        Ok(length)
    }

    fn decode_uint<'py>(&mut self, py: Python<'py>, subtype: u8) -> PyResult<DecoderResult<'py>> {
        // Major tag 0
        let uint: u64 = self.decode_length_finite(py, subtype)?;
        Ok(Value(uint.into_bound_py_any(py)?))
    }

    fn decode_negint<'py>(&mut self, py: Python<'py>, subtype: u8) -> PyResult<DecoderResult<'py>> {
        // Major tag 1
        let uint: u64 = self.decode_length_finite(py, subtype)?;
        let signed_int = -(uint as i128) - 1;
        Ok(Value(signed_int.into_bound_py_any(py)?))
    }

    fn decode_bytestring<'py>(
        &mut self,
        py: Python<'py>,
        subtype: u8,
    ) -> PyResult<DecoderResult<'py>> {
        // Major tag 2
        match self.decode_length_as_usize(py, subtype)? {
            None => {
                // Indefinite length
                let sys_maxsize = *SYS_MAXSIZE.get(py).unwrap();
                let bytes = PyBytes::new_with_writer(py, 0, |writer| {
                    loop {
                        let (major_type, subtype) = self.read_major_and_subtype(py)?;
                        match (major_type, subtype) {
                            (2, _) => {
                                let length = self.decode_length_finite(py, subtype)?;
                                if length > sys_maxsize {
                                    return Err(CBORDecodeError::new_err(format!(
                                        "chunk too long in an indefinite bytestring chunk: {length}"
                                    )));
                                }
                                let length = length as usize;
                                let chunk = self.read(py, length)?;
                                writer.write_all(&chunk)?;
                            }
                            (7, 31) => break Ok(()), // break marker
                            _ => {
                                return Err(CBORDecodeError::new_err(format!(
                                    "non-byte string (major type {major_type}) found in indefinite \
                                    length byte string"
                                )));
                            }
                        }
                    }
                })?;
                Ok(Value(bytes.into_any()))
            }
            Some(length) if length <= 65536 => {
                let bytes = self.read_with(py, length, |bytes| PyBytes::new(py, bytes))?;
                Ok(StringValue(bytes.into_any(), length))
            }
            Some(length) => {
                // Incrementally read the bytestring, in chunks of 65536 bytes. The claimed
                // length is untrusted until the data has actually been read, so no more than
                // 64 KiB of it is reserved up front; a truncated payload claiming a huge length
                // can then force at most a 64 KiB allocation.
                let bytes = PyBytes::new_with_writer(py, length.min(65536), |writer| {
                    let mut remaining_length = length;
                    while remaining_length > 0 {
                        let chunk_size = remaining_length.min(65536);
                        let chunk = self.read(py, chunk_size)?;
                        remaining_length -= chunk_size;
                        writer.write_all(&chunk)?;
                    }
                    Ok(())
                })?;
                Ok(StringValue(bytes.into_any(), length))
            }
        }
    }

    fn decode_string<'py>(
        &mut self,
        py: Python<'py>,
        subtype: u8,
        map_key_cache: Option<&mut MapKeyCache<'py>>,
    ) -> PyResult<DecoderResult<'py>> {
        // Major tag 3
        match self.decode_length_as_usize(py, subtype)? {
            None => {
                // Indefinite length
                let mut parts: Vec<Bound<'py, PyString>> = Vec::new();
                loop {
                    let (major_type, subtype) = self.read_major_and_subtype(py)?;
                    let sys_maxsize = *SYS_MAXSIZE.get(py).unwrap();
                    match (major_type, subtype) {
                        (3, _) => {
                            let length = self.decode_length_finite(py, subtype)?;
                            if length > sys_maxsize {
                                return Err(CBORDecodeError::new_err(format!(
                                    "chunk too long in an indefinite text string chunk: {length}"
                                )));
                            }
                            let length = length as usize;
                            let bytes = self.read(py, length)?;
                            let decoded = match self.str_errors.as_ref() {
                                None => PyString::from_bytes(py, bytes.as_slice()),
                                Some(str_errors) => bytes
                                    .into_bound_py_any(py)?
                                    .call_method1(
                                        intern!(py, "decode"),
                                        (intern!(py, "utf-8"), str_errors),
                                    )
                                    .and_then(|string| string.cast_into().map_err(PyErr::from)),
                            }?;
                            parts.push(decoded);
                        }
                        (7, 31) => {
                            // break marker
                            break PyString::new(py, "")
                                .call_method1(intern!(py, "join"), (PyList::new(py, parts)?,))
                                .map(|joined| Value(joined.into_any()));
                        }
                        _ => {
                            return Err(CBORDecodeError::new_err(format!(
                                "non-text string (major type {major_type}) found in indefinite \
                                    length text string"
                            )));
                        }
                    }
                }
            }
            Some(length) if length <= 65536 && self.str_errors.is_none() => {
                let decoded_string = match map_key_cache {
                    // Strings shorter than 2 bytes are already cached by Python
                    Some(cache) if (2..=MAX_CACHED_KEY_LENGTH).contains(&length) => {
                        self.read_with(py, length, |bytes| cache.get_or_decode(py, bytes))?
                    }
                    _ => self.read_with(py, length, |bytes| PyString::from_bytes(py, bytes))?,
                }?;
                Ok(StringValue(decoded_string.into_any(), length))
            }
            Some(length) if length <= 65536 => {
                let bytes = self.read(py, length)?;
                let str_errors = self.str_errors.as_ref().unwrap();
                let decoded_string = bytes.into_bound_py_any(py)?.call_method1(
                    intern!(py, "decode"),
                    (intern!(py, "utf-8"), str_errors.bind(py)),
                )?;
                Ok(StringValue(decoded_string, length))
            }
            Some(length) => {
                // Read the string into a single bytes object in chunks of 65536 bytes, then
                // decode it in one pass. As with the bytestring path, the claimed length is
                // untrusted until the data has actually been read, so no more than 64 KiB of it
                // is reserved up front; a truncated payload claiming a huge length can then force
                // at most a 64 KiB allocation. Decoding the assembled bytes as a whole also keeps
                // multi-byte characters straddling a chunk boundary intact, so no incremental
                // decoder is needed.
                let bytes = PyBytes::new_with_writer(py, length.min(65536), |writer| {
                    let mut remaining_length = length;
                    while remaining_length > 0 {
                        let chunk_size = remaining_length.min(65536);
                        let chunk = self.read(py, chunk_size)?;
                        remaining_length -= chunk_size;
                        writer.write_all(&chunk)?;
                    }
                    Ok(())
                })?;
                let errors = match self.str_errors.as_ref() {
                    None => None,
                    // set_str_errors only ever stores these values
                    Some(str_errors) => Some(match str_errors.to_str(py)? {
                        "ignore" => c"ignore",
                        "replace" => c"replace",
                        "backslashreplace" => c"backslashreplace",
                        "surrogateescape" => c"surrogateescape",
                        other => {
                            return Err(CBORDecodeError::new_err(format!(
                                "invalid str_errors value: '{other}'"
                            )));
                        }
                    }),
                };
                let decoded =
                    PyString::from_encoded_object(bytes.as_any(), Some(c"utf-8"), errors)?;
                Ok(StringValue(decoded.into_any(), length))
            }
        }
    }

    fn begin_array<'py>(
        &mut self,
        py: Python<'py>,
        subtype: u8,
        immutable: bool,
    ) -> PyResult<ContainerStart<'py>> {
        // Major tag 4
        let length = self.decode_length_as_usize(py, subtype)?;
        if length == Some(0) {
            return Ok(ContainerStart::Empty(if immutable {
                PyTuple::empty(py).into_any()
            } else {
                PyList::empty(py).into_any()
            }));
        }

        let (items, container) = if immutable {
            (ArrayItems::Tuple(Vec::new()), None)
        } else {
            let list = PyList::empty(py);
            let container = list.clone().into_any();
            (ArrayItems::List(list), Some(container))
        };
        Ok(ContainerStart::Frame(
            FrameKind::Array(ArrayFrame { items, length }),
            container,
            length.is_none(),
        ))
    }

    fn begin_map<'py>(
        &mut self,
        py: Python<'py>,
        subtype: u8,
        immutable: bool,
    ) -> PyResult<ContainerStart<'py>> {
        // Major tag 5
        let length = self.decode_length_as_usize(py, subtype)?;
        if length == Some(0) {
            let map = if immutable {
                create_frozen_dict(py, Vec::new())?
            } else {
                PyDict::new(py).into_any()
            };
            return Ok(ContainerStart::Empty(maybe_call_object_hook(
                py,
                map,
                self.object_hook.as_ref(),
                immutable,
            )?));
        }

        let (items, container) = if immutable {
            let seen_keys = if self.allow_duplicate_keys {
                None
            } else {
                Some(PySet::empty(py)?)
            };
            (
                MapItems::Frozen {
                    items: Vec::new(),
                    seen_keys,
                },
                None,
            )
        } else {
            let dict = PyDict::new(py);
            let container = dict.clone().into_any();
            (MapItems::Dict(dict), Some(container))
        };
        Ok(ContainerStart::Frame(
            FrameKind::Map(MapFrame {
                items,
                length,
                count: 0,
                key: None,
            }),
            container,
            length.is_none(),
        ))
    }

    fn decode_semantic<'py>(
        &mut self,
        py: Python<'py>,
        subtype: u8,
        immutable: bool,
    ) -> PyResult<DecoderResult<'py>> {
        let tagnum = self.decode_length_finite(py, subtype)?;
        if let Some(semantic_decoders) = &self.semantic_decoders {
            match semantic_decoders.bind(py).get_item(tagnum) {
                Ok(decoder) => {
                    let name = decoder.getattr_opt(intern!(py, NAME_ATTR))?;

                    // If these attributes are present, this callable was decorated with
                    // @shareable_decoder
                    return if let Some(name) = name {
                        let require_immutable: bool = decoder
                            .getattr_opt(intern!(py, IMMUTABLE_ATTR))?
                            .map(|x| x.is_truthy())
                            .transpose()?
                            .unwrap_or(false);
                        let retval = decoder.call1((immutable,))?;
                        let tuple: Bound<'_, PyTuple> = retval.cast_into()?;
                        if tuple.len() != 2 {
                            return Err(CBORDecodeError::new_err(format!(
                                "{decoder} returned a tuple of {} items, expected 2",
                                tuple.len()
                            )));
                        }
                        let container: Bound<'_, PyAny> = tuple.get_item(0)?.cast_into()?;
                        let callback: Bound<'_, PyAny> = tuple.get_item(1)?.cast_into()?;
                        Ok(BeginFrame(
                            Box::new(
                                move |item, _immutable: bool| -> PyResult<DecoderResult<'py>> {
                                    callback.call1((item,)).map(CompleteFrame)
                                },
                            ),
                            require_immutable,
                            if container.is_none() {
                                None
                            } else {
                                Some(container)
                            },
                            if name.is_none() {
                                DisplayName::SemanticTag(tagnum)
                            } else {
                                DisplayName::PythonName(name.clone())
                            },
                            false,
                        ))
                    } else {
                        let callback =
                            move |item, new_immutable: bool| -> PyResult<DecoderResult<'py>> {
                                decoder.call1((item, new_immutable)).map(CompleteFrame)
                            };
                        Ok(BeginFrame(
                            Box::new(callback),
                            immutable,
                            None,
                            DisplayName::SemanticTag(tagnum),
                            false,
                        ))
                    };
                }
                Err(e) if e.is_instance_of::<PyLookupError>(py) => {}
                Err(e) => return Err(e),
            }
        };

        // No semantic decoder lookup map – fall back to the hard coded switchboard
        let (callback, typename): (Box<DecoderCallback<'py>>, &str) = match tagnum {
            0 => (
                Box::new(Self::decode_datetime_string),
                "string-form datetime",
            ),
            1 => (Box::new(Self::decode_epoch_datetime), "epoch-form datetime"),
            2 => (Box::new(Self::decode_positive_bignum), "positive bignum"),
            3 => (Box::new(Self::decode_negative_bignum), "negative bignum"),
            4 => (Box::new(Self::decode_fraction), "decimal fraction"),
            5 => (Box::new(Self::decode_bigfloat), "bigfloat"),
            25 => (Box::new(Self::decode_stringref), "string reference"),
            28 => return Ok(Shareable),
            29 if !self.value_sharing => {
                return Err(CBORDecodeError::new_err(
                    "encountered a shared reference but value sharing has been disabled",
                ));
            }
            29 => (Box::new(Self::decode_sharedref), "shared reference"),
            30 => (Box::new(Self::decode_rational), "rational"),
            35 => (Box::new(Self::decode_regexp), "regular expression"),
            36 => (Box::new(Self::decode_mime), "MIME message"),
            37 => (Box::new(Self::decode_uuid), "UUID"),
            52 => (Box::new(Self::decode_ipv4), "IPv4 address"),
            54 => (Box::new(Self::decode_ipv6), "IPv6 address"),
            100 => (Box::new(Self::decode_epoch_date), "epoch-form date"),
            256 => return Ok(StringNamespace),
            258 => return self.decode_set(py, immutable),
            260 => (Box::new(Self::decode_ipaddress), "IP address"),
            261 => (Box::new(Self::decode_ipnetwork), "IP network"),
            1004 => (Box::new(Self::decode_date_string), "string-form date"),
            43000 => (Box::new(Self::decode_complex), "complex number"),
            55799 => (
                Box::new(Self::decode_self_describe_cbor),
                "self-described CBOR value",
            ),
            _ => {
                // For a tag with no designated decoder, check if we have a tag hook, and call
                // that with the tag object, using its return value as the decoded value.
                let tag = CBORTag::new(tagnum.into_bound_py_any(py)?, py.None().into_bound(py))?;
                let bound_tag = Bound::new(py, tag)?.into_any();
                let container = bound_tag.clone();
                let mut tag_hook = self
                    .tag_hook
                    .as_ref()
                    .map(|hook| hook.clone_ref(py).into_bound(py));
                let callback = Box::new(move |item: Bound<'py, PyAny>, _immutable: bool| {
                    let tag: &Bound<'py, CBORTag> = bound_tag.cast()?;
                    tag.borrow_mut().value = item.unbind();
                    if let Some(tag_hook) = tag_hook.take() {
                        tag_hook.call1((&bound_tag, immutable)).map(CompleteFrame)
                    } else {
                        Ok(CompleteFrame(bound_tag.clone()))
                    }
                });
                return Ok(BeginFrame(
                    callback,
                    true,
                    Some(container),
                    DisplayName::SemanticTag(tagnum),
                    false,
                ));
            }
        };
        Ok(BeginFrame(
            callback,
            true,
            None,
            DisplayName::String(typename),
            false,
        ))
    }

    fn decode_special<'py>(
        &mut self,
        py: Python<'py>,
        subtype: u8,
    ) -> PyResult<DecoderResult<'py>> {
        // Major tag 7
        match subtype {
            0..20 => {
                let value = subtype.into_pyobject(py)?;
                CBORSimpleValue::new(value)?.into_bound_py_any(py)
            }
            20 => Ok(false.into_bound_py_any(py)?),
            21 => Ok(true.into_bound_py_any(py)?),
            22 => Ok(py.None().into_bound_py_any(py)?),
            23 => Ok(UNDEFINED.get(py).unwrap().into_bound_py_any(py)?),
            24 => {
                let value = self.read_exact::<1>(py)?[0];
                if value < 0x20 {
                    return Err(CBORDecodeError::new_err(
                        "invalid two-byte sequence for simple value",
                    ));
                }
                CBORSimpleValue::new(value.into_pyobject(py)?)?.into_bound_py_any(py)
            }
            25 => {
                let bytes = self.read_exact::<2>(py)?;
                f16::from_be_bytes(bytes).to_f32().into_bound_py_any(py)
            }
            26 => {
                let bytes = self.read_exact::<4>(py)?;
                f32::from_be_bytes(bytes).into_bound_py_any(py)
            }
            27 => {
                let bytes = self.read_exact::<8>(py)?;
                f64::from_be_bytes(bytes).into_bound_py_any(py)
            }
            31 => Ok(BREAK_MARKER.get(py).unwrap().into_bound_py_any(py)?),
            _ => Err(CBORDecodeError::new_err(format!(
                "undefined reserved major type 7 subtype 0x{subtype:x}"
            ))),
        }
        .map(Value)
    }

    //
    // Decoders for semantic tags (major tag 6)
    //

    fn decode_datetime_string<'py>(
        value: Bound<'py, PyAny>,
        _immutable: bool,
    ) -> PyResult<DecoderResult<'py>> {
        // Semantic tag 0
        let py = value.py();
        let value_type = value.get_type();
        let datetime_str: Bound<'py, PyString> = value.cast_into().map_err(|e| {
            create_exc_from(
                py,
                CBORDecodeError::new_err(format!(
                    "expected string for tag, got {} instead",
                    value_type
                )),
                Some(PyErr::from(e)),
            )
        })?;

        let parsed = DATETIME_FROMISOFORMAT.get(py)?.call1((&datetime_str,))?;
        if parsed.getattr(intern!(py, "tzinfo"))?.is_none() {
            return Err(CBORDecodeError::new_err(
                "invalid datetime string (missing UTC offset)",
            ));
        }

        Ok(CompleteFrame(parsed))
    }

    fn decode_epoch_datetime(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 1
        let py = value.py();
        let utc = UTC.get(py)?;
        DATETIME_FROMTIMESTAMP
            .get(py)?
            .call1((value, utc))
            .map(CompleteFrame)
    }

    fn decode_positive_bignum(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 2
        let py = value.py();
        let payload = require_bignum_bytes(value)?;
        INT_FROMBYTES
            .get(py)?
            .call1((payload, intern!(py, "big")))
            .map(CompleteFrame)
    }

    fn decode_negative_bignum(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 3
        let py = value.py();
        let payload = require_bignum_bytes(value)?;
        let int = INT_FROMBYTES
            .get(py)?
            .call1((payload, intern!(py, "big")))?;
        int.neg()?.add(-1).map(CompleteFrame)
    }

    fn decode_fraction(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 4
        let py = value.py();
        let tuple = require_tuple(value, 2)?;
        let decimal_class = DECIMAL_TYPE.get(py)?;
        {
            let exp = require_integer(tuple.get_item(0)?, "exponent")?;
            let mantissa = require_integer(tuple.get_item(1)?, "mantissa")?;
            // Converting through str() applies Python's integer string conversion limit
            // (sys.get_int_max_str_digits()); Decimal(int) takes quadratic time on huge values
            let sig_tuple = decimal_class
                .call1((mantissa.str()?,))?
                .call_method0(intern!(py, "as_tuple"))?
                .cast_into::<PyTuple>()?;
            let sign = sig_tuple.get_item(0)?;
            let digits = sig_tuple.get_item(1)?;
            let args_tuple = PyTuple::new(py, [sign, digits, exp.into_any()])?;
            decimal_class.call1((args_tuple,)).map(CompleteFrame)
        }
    }

    fn decode_bigfloat(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 5
        let py = value.py();
        let tuple = require_tuple(value, 2)?;
        let exponent = require_integer(tuple.get_item(0)?, "exponent")?;
        let mantissa = require_integer(tuple.get_item(1)?, "mantissa")?;

        // The value is mantissa * 2**exponent (RFC 8949 section 3.4.4).  Calculate the exact
        // result in a private decimal context, since the caller's context precision would
        // otherwise round it.  For a negative exponent the exact result is
        // mantissa * 5**-exponent * 10**exponent.  See decode_fraction() for why the mantissa is
        // converted through str().
        let exponent_value: i64 = exponent
            .extract()
            .map_err(|_| PyValueError::new_err("exponent is out of range"))?;
        if exponent_value.unsigned_abs() > MAX_BIGFLOAT_EXPONENT {
            return Err(PyValueError::new_err("exponent is out of range"));
        }

        let mantissa_bits: i64 = mantissa
            .call_method0(intern!(py, "bit_length"))?
            .extract()?;
        let precision = if exponent_value >= 0 {
            ((mantissa_bits + exponent_value) as f64 * LOG10_2) as i64 + 3
        } else {
            (mantissa_bits as f64 * LOG10_2 - exponent_value as f64 * LOG10_5) as i64 + 3
        };
        let decimal = py.import(intern!(py, "decimal"))?;
        let context = decimal.getattr(intern!(py, "Context"))?.call1((
            precision,
            py.None(),
            decimal.getattr(intern!(py, "MIN_EMIN"))?,
            decimal.getattr(intern!(py, "MAX_EMAX"))?,
        ))?;
        let mantissa_decimal =
            context.call_method1(intern!(py, "create_decimal"), (mantissa.str()?,))?;
        let base = PyInt::new(py, if exponent_value >= 0 { 2 } else { 5 });
        let power = context.call_method1(
            intern!(py, "power"),
            (base, PyInt::new(py, exponent_value.abs())),
        )?;
        let product = context.call_method1(intern!(py, "multiply"), (mantissa_decimal, power))?;
        if exponent_value < 0 {
            context
                .call_method1(intern!(py, "scaleb"), (product, exponent_value))
                .map(CompleteFrame)
        } else {
            Ok(CompleteFrame(product))
        }
    }

    fn decode_stringref(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 25
        let index: usize = value.extract()?;
        Ok(StringReference(index))
    }

    fn decode_sharedref(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 29
        let index: usize = value.extract()?;
        Ok(SharedReference(index))
    }

    fn decode_rational(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 30
        let py = value.py();
        let tuple = require_tuple(value, 2)?;
        let numerator = require_integer(tuple.get_item(0)?, "numerator")?;
        let denominator = require_integer(tuple.get_item(1)?, "denominator")?;
        FRACTION_TYPE
            .get(py)?
            .call1((numerator, denominator))
            .map(CompleteFrame)
    }

    fn decode_regexp(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 35
        RE_COMPILE
            .get(value.py())?
            .call1((value,))
            .map(CompleteFrame)
    }

    fn decode_mime(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 36
        let py = value.py();
        let parser = EMAIL_PARSER.get(py)?.call0()?;
        parser
            .call_method1(intern!(py, "parsestr"), (value,))
            .map(CompleteFrame)
    }

    fn decode_uuid(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 37
        let py = value.py();
        let kwargs = PyDict::new(py);
        kwargs.set_item(intern!(py, "bytes"), value.cast_into::<PyBytes>()?)?;
        UUID_TYPE
            .get(py)?
            .call((), Some(&kwargs))
            .map(CompleteFrame)
    }

    fn decode_ipv4(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 52
        let py = value.py();
        let addr = if let Ok(bytes) = value.cast::<PyBytes>() {
            // The decoded value was a bytestring, so this is an IPv4 address
            IPV4ADDRESS_TYPE.get(py)?.call1((bytes,))?
        } else if let Ok(tuple) = value.cast_into::<PyTuple>()
            && tuple.len() == 2
        {
            // The decoded value was a 2-item array. Check the types of the elements:
            // (int, bytes) -> network
            // (bytes, int) -> interface
            let first_item = tuple.get_item(0)?;
            let second_item = tuple.get_item(1)?;
            if let Ok(prefix) = first_item.cast::<PyInt>()
                && let Ok(address) = second_item.cast::<PyBytes>()
            {
                let mut address_vec: Vec<u8> = address.extract()?;
                if address_vec.len() > 4 {
                    return Err(CBORDecodeError::new_err(format!(
                        "address byte string for IPv4 network is too long ({} bytes)",
                        address_vec.len()
                    )));
                }
                address_vec.resize(4, 0);
                IPV4NETWORK_TYPE.get(py)?.call1(((address_vec, prefix),))?
            } else if let Ok(address) = first_item.cast::<PyBytes>()
                && let Ok(prefix) = second_item.cast::<PyInt>()
            {
                IPV4INTERFACE_TYPE.get(py)?.call1(((address, prefix),))?
            } else {
                return Err(CBORDecodeError::new_err("invalid types in input array"));
            }
        } else {
            return Err(CBORDecodeError::new_err(
                "input value must be a bytestring or an array of 2 elements",
            ));
        };
        Ok(CompleteFrame(addr))
    }

    fn decode_ipv6(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 54
        let py = value.py();
        let ipv6addr_class = IPV6ADDRESS_TYPE.get(py)?;
        let addr = if let Ok(bytes) = value.cast::<PyBytes>() {
            // The decoded value was a bytestring, so this is an IPv6 address
            ipv6addr_class.call1((bytes,))?
        } else if let Ok(tuple) = value.cast_into::<PyTuple>()
            && (2..=3).contains(&tuple.len())
        {
            // The decoded value was a 2-item (or 3 with zone ID) array.
            // Check the types of the elements:
            // (bytes, null) -> scoped address
            // (int, bytes)  -> network
            // (bytes, int)  -> interface
            let first_item = tuple.get_item(0)?;
            let second_item = tuple.get_item(1)?;
            let zone_id = tuple.get_item(2).ok();

            // Format the zone ID suffix if a zone ID was included
            // (bytes or integer as the last item of a 3-tuple)
            let zone_id_suffix = if let Some(zone_id) = zone_id {
                if let Ok(zone_id_bytes) = zone_id.cast::<PyBytes>() {
                    let zone_id_str = String::from_utf8(zone_id_bytes.as_bytes().to_vec())?;
                    format!("%{zone_id_str}")
                } else if let Ok(zone_id_int) = zone_id.cast::<PyInt>() {
                    format!("%{zone_id_int}")
                } else {
                    return Err(CBORDecodeError::new_err(
                        "zone ID must be an integer or a bytestring",
                    ));
                }
            } else {
                String::default()
            };

            if second_item.is_none()
                && let Ok(address) = first_item.cast::<PyBytes>()
            {
                // A scoped address is encoded as [address, null, zone id]; with no prefix
                // length it decodes to a bare IPv6 address rather than a network or interface.
                let addr_obj = ipv6addr_class.call1((address,))?;
                ipv6addr_class.call1((format!("{addr_obj}{zone_id_suffix}"),))?
            } else {
                let (class, addr_bytes, prefix) = if let Ok(prefix) = first_item.cast::<PyInt>()
                    && let Ok(address) = second_item.cast::<PyBytes>()
                {
                    let mut address_vec: Vec<u8> = address.extract()?;
                    if address_vec.len() > 16 {
                        return Err(CBORDecodeError::new_err(format!(
                            "address byte string for IPv6 network is too long ({} bytes)",
                            address_vec.len()
                        )));
                    }
                    address_vec.resize(16, 0);
                    Ok((
                        IPV6NETWORK_TYPE.get(py)?,
                        PyBytes::new(py, address_vec.as_slice()),
                        prefix,
                    ))
                } else if let Ok(address) = first_item.cast_into::<PyBytes>()
                    && let Ok(prefix) = second_item.cast::<PyInt>()
                {
                    Ok((IPV6INTERFACE_TYPE.get(py)?, address, prefix))
                } else {
                    Err(CBORDecodeError::new_err("invalid types in input array"))
                }?;
                let addr_obj = ipv6addr_class.call1((addr_bytes,))?;
                let formatted_addr = format!("{addr_obj}{zone_id_suffix}/{prefix}");
                class.call1((formatted_addr,))?
            }
        } else {
            return Err(CBORDecodeError::new_err(
                "input value must be a bytestring or an array of 2 elements",
            ));
        };
        Ok(CompleteFrame(addr))
    }

    fn decode_epoch_date(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 100
        let py = value.py();
        let ordinal = value.add(719163)?;
        DATE_FROMORDINAL
            .get(py)?
            .call1((ordinal,))
            .map(CompleteFrame)
    }

    fn decode_ipaddress(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 260 (deprecated)
        let py = value.py();
        let value = value.cast_into::<PyBytes>()?;
        let addr_obj = match value.len()? {
            4 | 16 => IPADDRESS_FUNC.get(py)?.call1((value,)),
            6 => Ok(Bound::new(py, CBORTag::new_internal(260, value.into_any()))?.into_any()), // MAC address
            length => Err(CBORDecodeError::new_err(format!(
                "invalid IP address length ({length})"
            ))),
        }?;
        Ok(CompleteFrame(addr_obj))
    }

    fn decode_ipnetwork<'py>(
        value: Bound<'py, PyAny>,
        _immutable: bool,
    ) -> PyResult<DecoderResult<'py>> {
        // Semantic tag 261 (deprecated)
        let py = value.py();
        let value: Bound<'py, PyMapping> = value.cast_into()?;
        let length = value.len()?;
        if length != 1 {
            return Err(CBORDecodeError::new_err(format!(
                "invalid input map length for IP network: {}",
                length
            )));
        }
        let first_item = value.items()?.get_item(0)?;
        let mask_length = first_item.get_item(1)?;
        if !mask_length.is_exact_instance_of::<PyInt>() {
            return Err(CBORDecodeError::new_err(format!(
                "invalid mask length for IP network: {}",
                describe_value(&mask_length)?
            )));
        }

        // The ipaddress module includes the repr() of an invalid address in its exceptions
        let address = first_item.get_item(0)?;
        if !is_scalar(&address) {
            return Err(CBORDecodeError::new_err(format!(
                "invalid address for IP network: {}",
                describe_value(&address)?
            )));
        }

        let addr_obj = match IPNETWORK_FUNC.get(py)?.call1((&first_item,)) {
            Ok(ip_network) => Ok(ip_network),
            Err(e) => {
                // A CompleteFrameError may indicate that the bytestring has host bits set, so try parsing
                // it as an IP interface instead
                if e.is_instance_of::<PyValueError>(py) {
                    IPINTERFACE_FUNC.get(py)?.call1((first_item,))
                } else {
                    Err(e)
                }
            }
        }?;
        Ok(CompleteFrame(addr_obj))
    }

    fn decode_date_string(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 1004
        let py = value.py();
        let date = DATE_FROMISOFORMAT.get(py)?.call1((value,))?;
        Ok(CompleteFrame(date))
    }

    fn decode_complex(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 43000
        let py = value.py();
        let tuple = require_tuple(value, 2)?;
        let real: f64 = tuple.get_item(0)?.extract()?;
        let imag: f64 = tuple.get_item(1)?.extract()?;
        Ok(CompleteFrame(
            PyComplex::from_doubles(py, real, imag).into_any(),
        ))
    }

    fn decode_self_describe_cbor(value: Bound<PyAny>, _immutable: bool) -> PyResult<DecoderResult> {
        // Semantic tag 55799
        Ok(CompleteFrame(value))
    }

    fn decode_set<'py>(
        &mut self,
        py: Python<'py>,
        immutable: bool,
    ) -> PyResult<DecoderResult<'py>> {
        // Semantic tag 258
        let mut set_or_none = if immutable {
            None
        } else {
            Some(PySet::empty(py)?.into_any())
        };
        let container = set_or_none.clone();
        let strict_hashable_types = self.strict_hashable_types;
        let callback = move |item: Bound<'py, PyAny>, _immutable: bool| {
            let members = require_array(item)?;
            if strict_hashable_types {
                for element in members.iter() {
                    check_hashable_type(&element, "set element")?;
                }
            }
            let container: Bound<'py, PyAny> = if let Some(set) = set_or_none.take() {
                set.call_method1(intern!(py, "update"), (&members,))?;
                set.into_any()
            } else {
                PyFrozenSet::new(py, members)?.into_any()
            };
            Ok(CompleteFrame(container))
        };
        Ok(BeginFrame(
            Box::new(callback),
            true,
            container,
            DisplayName::String("set"),
            false,
        ))
    }
}

#[pymethods]
impl CBORDecoder {
    #[new]
    #[pyo3(signature = (
        fp,
        *,
        tag_hook = None,
        object_hook = None,
        semantic_decoders = None,
        str_errors = "strict",
        read_size = 4096,
        max_depth = 400,
        allow_indefinite = true,
        allow_duplicate_keys = true,
        strict_hashable_types = false,
        value_sharing = true,
    ))]
    pub fn new(
        py: Python<'_>,
        fp: &Bound<'_, PyAny>,
        tag_hook: Option<&Bound<'_, PyAny>>,
        object_hook: Option<&Bound<'_, PyAny>>,
        semantic_decoders: Option<&Bound<'_, PyMapping>>,
        str_errors: &str,
        read_size: usize,
        max_depth: usize,
        allow_indefinite: bool,
        allow_duplicate_keys: bool,
        strict_hashable_types: bool,
        value_sharing: bool,
    ) -> PyResult<Self> {
        Self::new_internal(
            py,
            Some(fp),
            None,
            tag_hook,
            object_hook,
            semantic_decoders,
            str_errors,
            read_size,
            max_depth,
            allow_indefinite,
            allow_duplicate_keys,
            strict_hashable_types,
            value_sharing,
        )
    }

    #[getter]
    fn fp(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.fp.as_ref().map(|fp| fp.clone_ref(py))
    }

    #[setter]
    fn set_fp(&mut self, fp: &Bound<'_, PyAny>) -> PyResult<()> {
        let result = fp.call_method0("readable");
        if let Ok(readable) = &result
            && readable.is_truthy()?
        {
            self.fp_is_seekable = fp.call_method0("seekable")?.is_truthy()?;
            let fp = fp.clone();
            self.read_method = Some(fp.getattr("read")?.unbind());
            self.fp = Some(fp.unbind());
            self.available_bytes = 0;
            self.read_position = 0;
            self.buffer = None;
            Ok(())
        } else {
            raise_exc_from(
                fp.py(),
                PyValueError::new_err("fp must be a readable file-like object"),
                result.err(),
            )
        }
    }

    #[getter]
    fn tag_hook(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.tag_hook
            .as_ref()
            .map(|tag_hook| tag_hook.clone_ref(py))
    }

    #[setter]
    fn set_tag_hook(&mut self, tag_hook: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        if let Some(tag_hook) = tag_hook {
            if !tag_hook.is_callable() {
                return Err(PyErr::new::<PyTypeError, _>(
                    "tag_hook must be callable or None",
                ));
            }

            self.tag_hook = Some(tag_hook.clone().unbind());
        } else {
            self.tag_hook = None;
        }
        Ok(())
    }

    #[getter]
    fn object_hook(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.object_hook
            .as_ref()
            .map(|object_hook| object_hook.clone_ref(py))
    }

    #[setter]
    fn set_object_hook(&mut self, object_hook: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        if let Some(object_hook) = object_hook {
            if !object_hook.is_callable() {
                return Err(PyErr::new::<PyTypeError, _>(
                    "object_hook must be callable or None",
                ));
            }

            self.object_hook = Some(object_hook.clone().unbind());
        } else {
            self.object_hook = None;
        }
        Ok(())
    }

    #[getter]
    fn str_errors(&self, py: Python<'_>) -> Py<PyString> {
        if let Some(str_errors) = self.str_errors.as_ref() {
            str_errors.clone_ref(py)
        } else {
            intern!(py, "strict").clone().unbind()
        }
    }

    #[setter]
    fn set_str_errors(&mut self, str_errors: &Bound<'_, PyString>) -> PyResult<()> {
        let as_string: &str = str_errors.extract()?;
        self.str_errors = match as_string {
            "strict" => None,
            "ignore" | "replace" | "backslashreplace" | "surrogateescape" => {
                Some(str_errors.clone().unbind())
            }
            _ => {
                return Err(PyValueError::new_err(format!(
                    "invalid str_errors value: '{str_errors}'"
                )));
            }
        };
        Ok(())
    }

    /// Read bytes from the data stream.
    ///
    /// :param amount: the number of bytes to read
    #[pyo3(signature = (amount, /))]
    fn read(&mut self, py: Python<'_>, amount: usize) -> PyResult<Vec<u8>> {
        if amount == 0 {
            return Ok(Vec::default());
        }

        if self.available_bytes == 0 {
            // No buffer
            let (new_bytes, amount_read) = self.read_from_fp(py, amount)?;
            self.read_position = amount;
            self.available_bytes = amount_read - amount;
            let new_buffer = new_bytes.as_bytes()[..amount].to_vec();
            self.buffer = Some(new_bytes.unbind());
            Ok(new_buffer)
        } else if self.available_bytes < amount {
            // Combine the remnants of the partial buffer with new data read from the file
            let needed_bytes = amount - self.available_bytes;
            let mut concatenated_buffer: Vec<u8> =
                self.buffer.take().unwrap().as_bytes(py)[self.read_position..].to_vec();
            let (new_bytes, amount_read) = self.read_from_fp(py, needed_bytes)?;
            concatenated_buffer.extend_from_slice(&new_bytes[..needed_bytes]);
            self.buffer = Some(new_bytes.unbind());
            self.available_bytes = amount_read - needed_bytes;
            self.read_position = needed_bytes;
            Ok(concatenated_buffer)
        } else {
            // Return a slice from the existing bytes object
            let vec = self.buffer.as_ref().unwrap().as_bytes(py)
                [self.read_position..self.read_position + amount]
                .to_vec();
            self.available_bytes -= amount;
            self.read_position += amount;
            Ok(vec)
        }
    }

    /// Decode the next value from the stream.
    ///
    /// :param immutable: if :data:`True`, decode the next item as an immutable type
    ///     (e.g. :class:`tuple` instead of a :class:`list`), if possible
    /// :return: the decoded object
    /// :raises CBORDecodeError: if there is any problem decoding the stream
    #[pyo3(signature = (*, immutable = false))]
    pub fn decode<'py>(&mut self, py: Python<'py>, immutable: bool) -> PyResult<Bound<'py, PyAny>> {
        let mut frames: Vec<StackFrame> = Vec::new();

        #[inline(always)]
        fn add_frame<'a>(
            frames: &mut Vec<StackFrame<'a>>,
            max_depth: usize,
            frame: StackFrame<'a>,
        ) -> PyResult<()> {
            if frames.len() == max_depth {
                return Err(CBORDecodeError::new_err(format!(
                    "maximum container nesting depth ({max_depth}) exceeded",
                )));
            }

            frames.push(frame);
            Ok(())
        }

        /// Push a new frame for a container or a semantic tag.
        ///
        /// If the frame on top of the stack is a shareable marker, the container replaces it and
        /// is registered right away so cyclic references can resolve to it.
        #[inline(always)]
        fn begin_frame<'a>(
            frames: &mut Vec<StackFrame<'a>>,
            shareables: &mut [Option<(Bound<'a, PyAny>, usize)>],
            max_depth: usize,
            immutable: bool,
            kind: FrameKind<'a>,
            container: Option<Bound<'a, PyAny>>,
            typename: DisplayName<'a>,
            accepts_break: bool,
        ) -> PyResult<()> {
            let mut shareable_index = None;
            if let Some(frame) = frames.last_mut()
                && matches!(frame.kind, FrameKind::Shareable)
                && let Some(container) = container
                && let Some(index) = frame.shareable_index
            {
                frames.pop();
                // The depth is not known until the container is complete, but any
                // reference to it before that can only create a cycle back to it
                shareables[index] = Some((container, 0));
                shareable_index = Some(index);
            }
            add_frame(
                frames,
                max_depth,
                StackFrame {
                    immutable,
                    kind,
                    shareable_index,
                    typename,
                    accepts_break,
                    max_child_depth: 0,
                },
            )
        }

        fn wrap_exception(py: Python<'_>, err: PyErr, typename: &DisplayName) -> PyErr {
            if err.is_instance_of::<CBORDecodeEOF>(py) {
                err
            } else if err.is_instance_of::<CBORDecodeError>(py) {
                CBORDecodeError::new_err(format!(
                    "error decoding {}: {}",
                    typename,
                    err.arguments(py)
                ))
            } else {
                create_exc_from(
                    py,
                    CBORDecodeError::new_err(format!("error decoding {}", typename)),
                    Some(err),
                )
            }
        }

        fn finalize_error(py: Python<'_>, err: PyErr) -> PyErr {
            // If an Exception was raised, wrap it in a CBORDecodeError
            // If a ValueError was raised, wrap it in a CBORDecodeError
            if err.is_instance_of::<CBORDecodeError>(py) {
                err
            } else if err.is_instance_of::<PyValueError>(py)
                || err.is_instance_of::<PyException>(py)
            {
                create_exc_from(py, CBORDecodeError::new_err(err.to_string()), Some(err))
            } else {
                err
            }
        }

        // Each shareable is stored along with its depth (see value_depth below)
        let mut shareables: Vec<Option<(Bound<'py, PyAny>, usize)>> = Vec::new();
        let mut string_namespaces: Vec<Vec<Bound<'py, PyAny>>> = Vec::new();
        let mut map_key_cache = MapKeyCache::new();
        let mut value: Option<Bound<'py, PyAny>> = None;
        // The number of nested frames it took to build the current value. Tracked so that shared
        // references cannot be used to build an object graph deeper than max_depth.
        let mut value_depth: usize = 0;
        let mut current_immutable: bool = immutable;
        let break_marker = BREAK_MARKER.get(py).unwrap().bind(py);
        loop {
            // Errors are handled right away instead of matching on PyResult<DecoderResult> below,
            // as moving that large value around turned out to be surprisingly slow
            let result: DecoderResult<'py> = if let Some(previous_value) = value.take() {
                // Call the decoder callback of the last frame
                let frame = frames.last_mut().unwrap();
                frame.max_child_depth = frame.max_child_depth.max(value_depth);

                // The break stop code is not a data item; it may only terminate an indefinite-length
                // array or map (RFC 8949 section 3.2.1). Reject it anywhere else so the internal
                // break marker never reaches decoded output.
                if previous_value.is(break_marker) && !frame.accepts_break {
                    return Err(CBORDecodeError::new_err(
                        "break code encountered where a data item was expected",
                    ));
                }

                'deliver: {
                    let added = match &mut frame.kind {
                        FrameKind::Array(array) => array.add_item(py, previous_value, break_marker),
                        FrameKind::Map(map) => map.add_item(py, previous_value, break_marker, self),
                        FrameKind::Callback(callback) => {
                            match callback(previous_value, frame.immutable) {
                                Ok(result) => break 'deliver result,
                                Err(e) => Err(Box::new(e)),
                            }
                        }
                        FrameKind::StringNamespace => {
                            string_namespaces
                                .pop()
                                .expect("no string namespaces to pop from");
                            Ok(AddedItem::Complete(previous_value))
                        }
                        FrameKind::Shareable => {
                            let index = frame.shareable_index.expect("shareable index missing");
                            shareables[index].get_or_insert_with(|| (previous_value.clone(), 0));
                            Ok(AddedItem::Complete(previous_value))
                        }
                    };
                    match added {
                        Ok(AddedItem::Continue(require_immutable)) => {
                            ContinueFrame(require_immutable)
                        }
                        Ok(AddedItem::Complete(value)) => CompleteFrame(value),
                        Err(e) => {
                            let err = wrap_exception(py, *e, &frame.typename);
                            return Err(finalize_error(py, err));
                        }
                    }
                }
            } else {
                let (major_type, subtype) = self.read_major_and_subtype(py)?;
                let result = match major_type {
                    0 => self.decode_uint(py, subtype),
                    1 => self.decode_negint(py, subtype),
                    2 => self.decode_bytestring(py, subtype),
                    3 => {
                        let expects_map_key = frames.last().is_some_and(
                            |f| matches!(&f.kind, FrameKind::Map(map) if map.key.is_none()),
                        );
                        self.decode_string(
                            py,
                            subtype,
                            expects_map_key.then_some(&mut map_key_cache),
                        )
                    }
                    4 | 5 => {
                        // Arrays and maps push their frames directly, rather than returning
                        // them through DecoderResult
                        let start = if major_type == 4 {
                            self.begin_array(py, subtype, current_immutable)
                        } else {
                            self.begin_map(py, subtype, current_immutable)
                        };
                        match start {
                            Ok(ContainerStart::Empty(container)) => Ok(Value(container)),
                            Ok(ContainerStart::Frame(kind, container, indefinite)) => {
                                // Map keys must be immutable
                                current_immutable = current_immutable || major_type == 5;
                                begin_frame(
                                    &mut frames,
                                    &mut shareables,
                                    self.max_depth,
                                    current_immutable,
                                    kind,
                                    container,
                                    DisplayName::String(if major_type == 4 {
                                        "array"
                                    } else {
                                        "map"
                                    }),
                                    indefinite,
                                )?;
                                continue;
                            }
                            Err(e) => Err(e),
                        }
                    }
                    6 => self.decode_semantic(py, subtype, current_immutable),
                    7 => self.decode_special(py, subtype),
                    _ => Err(CBORDecodeError::new_err(format!(
                        "invalid major type: {major_type}"
                    ))),
                };
                match result {
                    Ok(result) => result,
                    Err(e) => {
                        let typename = match major_type {
                            0 => "unsigned integer",
                            1 => "negative integer",
                            2 => "byte string",
                            3 => "text string",
                            4 => "array",
                            5 => "map",
                            6 => "semantic tag",
                            7 => "special value",
                            _ => {
                                unreachable!("invalid major types should have been handled earlier")
                            }
                        };
                        let err = wrap_exception(py, e, &DisplayName::String(typename));
                        return Err(finalize_error(py, err));
                    }
                }
            };

            match result {
                BeginFrame(callback, requested_immutable, container, typename, accepts_break) => {
                    current_immutable = current_immutable || requested_immutable;
                    begin_frame(
                        &mut frames,
                        &mut shareables,
                        self.max_depth,
                        current_immutable,
                        FrameKind::Callback(callback),
                        container,
                        typename,
                        accepts_break,
                    )?;
                }
                ContinueFrame(require_immutable) => {
                    // If require_immutable is true, the next value must be immutable
                    // Otherwise, restore the immutable flag to the previous value
                    current_immutable = if frames.len() >= 2 {
                        frames.get(frames.len() - 2).unwrap().immutable
                    } else {
                        immutable
                    } || require_immutable;
                    frames.last_mut().unwrap().immutable = current_immutable;
                }
                CompleteFrame(new_value) => {
                    let frame = frames
                        .last()
                        .expect("received frame completion but there are no frames on the stack");
                    value_depth = frame.max_child_depth + 1;
                    // The finished value replaces the container registered up front, as
                    // object_hook or tag_hook may have substituted it
                    if let Some(index) = frame.shareable_index {
                        shareables[index] = Some((new_value.clone(), value_depth));
                    }
                    // Unlike pop(), this doesn't move the (fairly large) frame out of the vector
                    frames.truncate(frames.len() - 1);
                    current_immutable = frames.last().map_or(immutable, |frame| frame.immutable);
                    value = Some(new_value);
                }
                Value(new_value) => {
                    value_depth = 0;
                    value = Some(new_value);
                }
                StringNamespace => {
                    add_frame(
                        &mut frames,
                        self.max_depth,
                        StackFrame {
                            immutable: current_immutable,
                            kind: FrameKind::StringNamespace,
                            shareable_index: None,
                            typename: DisplayName::String("string namespace"),
                            accepts_break: false,
                            max_child_depth: 0,
                        },
                    )?;
                    string_namespaces.push(Vec::new());
                }
                StringValue(string, length) => {
                    // Conditionally add the string to the innermost string namespace
                    if let Some(namespace) = string_namespaces.last_mut()
                        && match namespace.len() {
                            0..24 => length >= 3,
                            24..256 => length >= 4,
                            256..65536 => length >= 5,
                            65536..=4294967295 => length >= 7,
                            _ => length >= 11,
                        }
                    {
                        namespace.push(string.clone());
                    }
                    value_depth = 0;
                    value = Some(string);
                }
                StringReference(index) => {
                    frames
                        .pop()
                        .expect("  received string reference but there are no frames on the stack");
                    if let Some(namespace) = string_namespaces.last() {
                        if let Some(string) = namespace.get(index) {
                            value_depth = 0;
                            value = Some(string.clone());
                        } else {
                            return Err(CBORDecodeError::new_err(format!(
                                "string reference {index} not found"
                            )));
                        }
                    } else {
                        return Err(CBORDecodeError::new_err(
                            "string reference outside of namespace",
                        ));
                    }
                    current_immutable = frames
                        .last()
                        .map_or(current_immutable, |frame| frame.immutable);
                }
                Shareable => {
                    add_frame(
                        &mut frames,
                        self.max_depth,
                        StackFrame {
                            immutable: current_immutable,
                            kind: FrameKind::Shareable,
                            shareable_index: Some(shareables.len()),
                            typename: DisplayName::String("shareable value"),
                            accepts_break: false,
                            max_child_depth: 0,
                        },
                    )?;
                    shareables.push(None);
                }
                SharedReference(index) => {
                    frames
                        .pop()
                        .expect("received shared reference but there are no frames on the stack");
                    value = match shareables.get(index) {
                        Some(Some((value, depth))) => {
                            // Without this check, chained shared references could be used to
                            // build an arbitrarily deep object graph without ever exceeding
                            // max_depth frames
                            if frames.len() + depth > self.max_depth {
                                return Err(CBORDecodeError::new_err(format!(
                                    "maximum container nesting depth ({}) exceeded",
                                    self.max_depth
                                )));
                            }
                            value_depth = *depth;
                            Some(value.clone())
                        }
                        Some(None) => {
                            return Err(CBORDecodeError::new_err(format!(
                                "shared value {index} has not been initialized"
                            )));
                        }
                        None => {
                            return Err(CBORDecodeError::new_err(format!(
                                "shared reference {index} not found"
                            )));
                        }
                    };
                    current_immutable = frames
                        .last()
                        .map_or(current_immutable, |frame| frame.immutable);
                }
            }

            if frames.is_empty() {
                // A break stop code decoded at the top level closes no container, so it is
                // ill-formed rather than a value to return.
                if value.as_ref().is_some_and(|v| v.is(break_marker)) {
                    return Err(CBORDecodeError::new_err(
                        "break code encountered where a data item was expected",
                    ));
                }
                // If fp was seekable and excess data has been read, empty the buffer and
                // rewind the file
                if self.available_bytes > 0
                    && let Some(fp) = &self.fp
                {
                    let offset = -(self.available_bytes as isize);
                    fp.call_method1(py, intern!(py, "seek"), (offset, SEEK_CUR))?;
                    self.buffer = None;
                    self.available_bytes = 0;
                    self.read_position = 0;
                }
                return Ok(value.expect("stack is empty but final return value is missing"));
            }
        }
    }
}
