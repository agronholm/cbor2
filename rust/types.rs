use crate::utils::PyImportable;
use pyo3::basic::CompareOp;
use pyo3::exceptions::{PyException, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::ffi;
use pyo3::prelude::PyAnyMethods;
use pyo3::types::{PyInt, PyNotImplemented};
use pyo3::{
    Bound, IntoPyObjectExt, Py, PyAny, PyResult, Python, create_exception, pyclass, pymethods,
};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

thread_local! {
    /// Identities of the CBORTags currently being hashed or compared. Used to detect
    /// self-referential tags and raise a catchable ``RuntimeError`` instead of
    /// overflowing the C stack (issue #202, GHSA-6rgc-8hxm-rj7p).
    static RUNNING_TAGS: RefCell<HashSet<*mut ffi::PyObject>> =
        RefCell::new(HashSet::new());

    /// Identities of the CBORTags currently being printed. Reentering one of these
    /// renders ``...`` like CPython containers do, so ``repr()`` of a self-referential
    /// tag terminates.
    static PRINTED_TAGS: RefCell<HashSet<*mut ffi::PyObject>> =
        RefCell::new(HashSet::new());
}

/// Marks a CBORTag as being processed for the duration of the enclosing operation and
/// removes the mark on drop. Refuses to mark it twice, raising a ``RuntimeError``
/// describing the tag as not ``verb``.
struct TagGuard {
    obj: *mut ffi::PyObject,
    printed: bool,
}

impl TagGuard {
    fn new(obj: *mut ffi::PyObject, verb: &str) -> PyResult<Self> {
        let (inserted, printed) = match verb {
            "printable" => (
                PRINTED_TAGS.with(|tags| tags.borrow_mut().insert(obj)),
                true,
            ),
            _ => (
                RUNNING_TAGS.with(|tags| tags.borrow_mut().insert(obj)),
                false,
            ),
        };
        if !inserted {
            return Err(PyRuntimeError::new_err(format!(
                "This CBORTag is not {verb} because it contains a reference to itself"
            )));
        }
        Ok(Self { obj, printed })
    }
}

impl Drop for TagGuard {
    fn drop(&mut self) {
        if self.printed {
            PRINTED_TAGS.with(|tags| tags.borrow_mut().remove(&self.obj));
        } else {
            RUNNING_TAGS.with(|tags| tags.borrow_mut().remove(&self.obj));
        }
    }
}

#[cfg(not(Py_3_15))]
use pyo3::types::{
    PyDict, PyDictMethods, PyFrozenSet, PyGenericAlias, PyIterator, PyString, PyTuple,
    PyTupleMethods, PyType,
};
#[cfg(not(Py_3_15))]
use pyo3::{PyErr, PyTypeInfo};

pub static DECIMAL_TYPE: PyImportable = PyImportable::new("decimal", "Decimal");
pub static FRACTION_TYPE: PyImportable = PyImportable::new("fractions", "Fraction");
pub static IPV4ADDRESS_TYPE: PyImportable = PyImportable::new("ipaddress", "IPv4Address");
pub static IPV4INTERFACE_TYPE: PyImportable = PyImportable::new("ipaddress", "IPv4Interface");
pub static IPV4NETWORK_TYPE: PyImportable = PyImportable::new("ipaddress", "IPv4Network");
pub static IPV6ADDRESS_TYPE: PyImportable = PyImportable::new("ipaddress", "IPv6Address");
pub static IPV6INTERFACE_TYPE: PyImportable = PyImportable::new("ipaddress", "IPv6Interface");
pub static IPV6NETWORK_TYPE: PyImportable = PyImportable::new("ipaddress", "IPv6Network");
pub static UUID_TYPE: PyImportable = PyImportable::new("uuid", "UUID");
#[cfg(not(Py_3_15))]
static DEEPCOPY_FUNC: PyImportable = PyImportable::new("copy", "deepcopy");

create_exception!(
    cbor2,
    CBORError,
    PyException,
    "Base class for errors that occur during CBOR encoding or decoding."
);
create_exception!(
    cbor2,
    CBOREncodeError,
    CBORError,
    "Raised for exceptions occurring during CBOR encoding."
);
create_exception!(
    cbor2,
    CBOREncodeTypeError,
    CBOREncodeError,
    "Raised when attempting to encode a type that cannot be serialized."
);
create_exception!(
    cbor2,
    CBOREncodeValueError,
    CBOREncodeError,
    "Raised when the CBOR encoder encounters an invalid value."
);
create_exception!(
    cbor2,
    CBORDecodeError,
    CBORError,
    "Raised for exceptions occurring during CBOR decoding."
);
create_exception!(
    cbor2,
    CBORDecodeEOF,
    CBORDecodeError,
    "Raised when decoding unexpectedly reaches EOF."
);

/// Represents a CBOR semantic tag.
///
/// :param tag: tag number
/// :param value: encapsulated value (any object)
#[pyclass(get_all, module = "cbor2")]
pub struct CBORTag {
    pub tag: u64,
    pub value: Py<PyAny>,
}

impl CBORTag {
    pub fn new_internal(tag: u64, value: Bound<'_, PyAny>) -> Self {
        Self {
            tag,
            value: value.unbind(),
        }
    }
}

#[pymethods]
impl CBORTag {
    #[new]
    pub fn new(tag: Bound<'_, PyAny>, value: Bound<'_, PyAny>) -> PyResult<Self> {
        let tag: u64 = tag.extract().map_err(|_| {
            PyTypeError::new_err("CBORTag tags must be positive integers less than 2**64")
        })?;
        Ok(Self::new_internal(tag, value))
    }

    fn __richcmp__<'py>(
        slf: Bound<'py, Self>,
        py: Python<'py>,
        other: &Bound<'py, PyAny>,
        op: CompareOp,
    ) -> PyResult<Bound<'py, PyAny>> {
        // Mirrors the CPython container fast path, and short-circuits a
        // self-referential tag compared to itself
        if slf.as_ptr() == other.as_ptr() {
            return op.matches(Ordering::Equal).into_bound_py_any(py);
        }

        if let Ok(other) = other.cast::<CBORTag>() {
            let _guard = TagGuard::new(slf.as_ptr(), "comparable")?;
            let self_ref = slf.try_borrow()?;
            let other_tag = other.borrow().tag;
            if self_ref.tag != other_tag {
                return op
                    .matches(self_ref.tag.cmp(&other_tag))
                    .into_bound_py_any(py);
            }
            let borrowed_other = other.borrow();
            let bound_self = self_ref.value.bind(py);
            let bound_other = borrowed_other.value.bind(py);
            let compare_result = match op {
                CompareOp::Eq => bound_self.eq(bound_other),
                CompareOp::Ne => bound_self.ne(bound_other),
                CompareOp::Lt => bound_self.lt(bound_other),
                CompareOp::Le => bound_self.le(bound_other),
                CompareOp::Gt => bound_self.gt(bound_other),
                CompareOp::Ge => bound_self.ge(bound_other),
            }?;
            compare_result.into_bound_py_any(py)
        } else {
            // Non-comparable types: signal NotImplemented to Python
            PyNotImplemented::get(py).into_bound_py_any(py)
        }
    }

    fn __hash__(slf: Bound<'_, Self>, py: Python<'_>) -> PyResult<u64> {
        let _guard = TagGuard::new(slf.as_ptr(), "hashable")?;
        let self_ref = slf.try_borrow()?;
        let mut hasher = DefaultHasher::new();
        hasher.write_u64(self_ref.tag);
        match self_ref.value.call_method0(py, "__hash__") {
            Ok(value_hash) => {
                hasher.write_isize(value_hash.extract(py)?);
                Ok(hasher.finish())
            }
            Err(cause) => {
                let exc = PyRuntimeError::new_err(
                    "This CBORTag is not hashable because its value is not hashable",
                );
                exc.set_cause(py, Some(cause));
                Err(exc)
            }
        }
    }

    fn __repr__(slf: Bound<'_, Self>, py: Python<'_>) -> PyResult<String> {
        let _guard = match TagGuard::new(slf.as_ptr(), "printable") {
            Ok(guard) => guard,
            // Mirrors the ``...`` CPython containers render for a repr in progress
            Err(_) => return Ok("...".to_string()),
        };
        let self_ref = slf.try_borrow()?;
        Ok(format!(
            "CBORTag({}, {})",
            self_ref.tag,
            self_ref.value.bind(py).repr()?
        ))
    }
}

/// Represents a CBOR "simple value".
///
/// :param value: the value (0-255)
#[pyclass(frozen, str = "{0}", module = "cbor2")]
#[derive(PartialEq, PartialOrd, Hash)]
pub struct CBORSimpleValue(pub u8);

#[pymethods]
impl CBORSimpleValue {
    #[new]
    pub fn new(value: Bound<'_, PyInt>) -> PyResult<Self> {
        if let Ok(integer) = value.extract::<u8>()
            && !(24..32).contains(&integer)
        {
            Ok(Self(integer))
        } else {
            Err(PyValueError::new_err(
                "simple value out of range (0..23, 32..255)",
            ))
        }
    }

    #[getter]
    fn value(&self) -> u8 {
        self.0
    }

    fn __richcmp__<'py>(
        &self,
        py: Python<'py>,
        other: &Bound<'py, PyAny>,
        op: CompareOp,
    ) -> PyResult<Bound<'py, PyAny>> {
        if let Ok(other) = other.cast::<CBORSimpleValue>() {
            let other_value = other.borrow().0;
            op.matches(self.0.cmp(&other_value)).into_bound_py_any(py)
        } else if let Ok(other) = other.extract::<u8>() {
            op.matches(self.0.cmp(&other)).into_bound_py_any(py)
        } else {
            // Non-comparable types: signal NotImplemented to Python
            PyNotImplemented::get(py).into_bound_py_any(py)
        }
    }

    fn __repr__(&self) -> String {
        format!("CBORSimpleValue({})", self.0)
    }

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        // __richcmp__ treats CBORSimpleValue(n) as equal to the integer n, so the hash has to
        // agree with that of the integer, otherwise the two are not interchangeable as mapping
        // keys or set members.
        self.0.into_bound_py_any(py)?.hash()
    }
}

/// A hashable, immutable mapping type.
///
/// The arguments to ``FrozenDict`` are processed just like those to ``dict``.
///
/// Available only on Python 3.14 and below. On Python 3.15, the decoder uses the built-in
/// :class:`frozendict` class instead.
#[cfg(not(Py_3_15))]
#[pyclass(mapping, name = "frozendict", module = "cbor2")]
pub struct FrozenDict {
    dict: Py<PyDict>,
    hash: Option<u64>,
}

#[cfg(not(Py_3_15))]
impl FrozenDict {
    pub fn from_dict(dict: Bound<'_, PyDict>) -> Self {
        Self {
            dict: dict.unbind(),
            hash: None,
        }
    }

    pub fn from_items<'py>(
        py: Python<'py>,
        items: Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
    ) -> PyResult<Bound<'py, Self>> {
        let dict = PyDict::new(py);
        for (key, value) in items {
            dict.set_item(key, value)?;
        }
        let frozendict = Self {
            dict: dict.unbind(),
            hash: None,
        };
        Bound::new(py, frozendict)
    }
}

#[cfg(not(Py_3_15))]
#[pymethods]
impl FrozenDict {
    #[new]
    #[pyo3(signature = (*args, **kwargs))]
    pub fn new(args: &Bound<'_, PyTuple>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        let dict_type = <PyDict as PyTypeInfo>::type_object(args.py());
        let dict: Py<PyDict> = dict_type.call(args, kwargs)?.cast_into()?.unbind();
        Ok(Self { dict, hash: None })
    }

    fn __reduce__<'py>(
        slf: &Bound<'py, Self>,
    ) -> PyResult<(Bound<'py, PyType>, (Bound<'py, PyDict>,))> {
        let py = slf.py();
        Ok((slf.get_type(), (slf.borrow().dict.bind(py).copy()?,)))
    }

    fn __deepcopy__<'py>(
        slf: &Bound<'py, Self>,
        memo: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let deepcopy = DEEPCOPY_FUNC.get(py)?;
        let dict = PyDict::new(py);
        let copy = Bound::new(py, Self::from_dict(dict.clone()))?;
        // Register the copy before copying the contents, so that references back to this object
        // (through a reference cycle) resolve to the copy
        memo.set_item(slf.as_ptr() as usize, &copy)?;
        let source = slf.borrow().dict.clone_ref(py);
        for (key, value) in source.bind(py).iter() {
            dict.set_item(deepcopy.call1((key, memo))?, deepcopy.call1((value, memo))?)?;
        }
        Ok(copy)
    }

    fn keys<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.dict.bind(py).call_method0("keys")
    }

    fn items<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.dict.bind(py).call_method0("items")
    }

    fn values<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.dict.bind(py).call_method0("values")
    }

    #[pyo3(signature = (key, /, default = None))]
    fn get<'py>(
        &self,
        py: Python<'py>,
        key: &Bound<'py, PyAny>,
        default: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.dict.bind(py).call_method1("get", (key, default))
    }

    #[classmethod]
    #[pyo3(signature = (key, /))]
    fn __class_getitem__<'py>(
        cls: &Bound<'py, PyType>,
        key: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = key.py();

        // Normalize key to a 2-tuple: MyClass[T1, T2]
        if let Ok(t) = key.cast::<PyTuple>() {
            if t.len() != 2 {
                return Err(PyErr::new::<PyTypeError, _>(
                    "frozendict[...] expects exactly 2 type arguments",
                ));
            }
        } else {
            // Handle the “one thing” case explicitly if you want, or just error
            return Err(PyErr::new::<PyTypeError, _>(
                "frozendict[...] expects exactly 2 type arguments",
            ));
        };

        // Create a types.GenericAlias: MyClass[T1, T2]
        let cls_any: &Bound<'_, PyAny> = cls.as_any();
        let alias = PyGenericAlias::new(py, cls_any, key)?;
        Ok(alias.into_any())
    }

    fn __eq__(&self, py: Python<'_>, other: &Bound<'_, PyAny>) -> PyResult<bool> {
        self.dict.bind(py).eq(other)
    }

    fn __contains__(&self, py: Python<'_>, key: Bound<'_, PyAny>) -> PyResult<bool> {
        self.dict.bind(py).contains(key)
    }

    fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyIterator>> {
        self.dict.bind(py).try_iter()
    }

    fn __len__(&self, py: Python<'_>) -> usize {
        self.dict.bind(py).len()
    }

    fn __getitem__<'py>(
        &self,
        py: Python<'py>,
        key: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.dict.bind(py).call_method1("__getitem__", (key,))
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        let dict_repr = self.dict.bind(py).repr()?;
        Ok(PyString::new(
            py,
            format!("frozendict({})", dict_repr).as_str(),
        ))
    }

    fn __hash__(&mut self, py: Python<'_>) -> PyResult<u64> {
        if (self.hash).is_none() {
            // Hash the items rather than the keys and values separately, so that the pairing
            // between them contributes to the hash
            let items_hash = PyFrozenSet::new(py, self.dict.bind(py).items())?.hash()?;
            let mut hasher = DefaultHasher::new();
            hasher.write_isize(items_hash);
            self.hash = Some(hasher.finish());
        }
        Ok(self.hash.unwrap())
    }
}

#[pyclass(frozen, module = "cbor2")]
pub struct UndefinedType;

#[pymethods]
impl UndefinedType {
    fn __repr__(&self) -> &str {
        "undefined"
    }

    fn __bool__(&self) -> bool {
        false
    }
}
