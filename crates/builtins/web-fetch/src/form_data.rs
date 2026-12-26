// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! <https://xhr.spec.whatwg.org/#interface-formdata>

use bytes::Bytes;
use core_runtime::{webidl_interface, webidl_methods, webidl_union, Traceable};
use data_url::mime::Mime;
use js::conversion::ToJSVal;
use js::error::{throw_type_error, ExnThrown};
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::iteration::{create_iter_result, pair_iterator_result, IterationKind};
use js::prelude::HandleValue;
use js::{Callable, Object};
use web_files::blob::Blob;
use web_files::file::{File, FileImpl};

use crate::multipart::{self, PartValue, Serializer};

/// The value argument of `append()` and `set()`: the `USVString` or the `Blob` of their
/// overloads.
#[webidl_union]
pub enum ValueInit<'a> {
    Blob(Blob<'a>),
    USVString(String),
}

/// <https://xhr.spec.whatwg.org/#formdataentryvalue>
#[js::must_root]
#[derive(Traceable)]
pub(crate) enum EntryValue {
    String(String),
    File(Heap<FileImpl>),
}

impl EntryValue {
    fn new(value: NewValue<'_>) -> Self {
        match value {
            NewValue::String(string) => Self::String(string),
            NewValue::File(file) => Self::File(Heap::from(file)),
        }
    }

    fn to_jsval<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        match self {
            Self::String(string) => string.as_str().to_jsval_throwing(scope),
            Self::File(file) => file.get(scope).to_jsval_throwing(scope),
        }
    }
}

/// <https://xhr.spec.whatwg.org/#concept-formdata-entry>
#[js::must_root]
#[derive(Traceable)]
pub(crate) struct Entry {
    name: String,
    value: EntryValue,
}

/// <https://xhr.spec.whatwg.org/#interface-formdata>
#[webidl_interface]
pub struct FormData {
    /// <https://xhr.spec.whatwg.org/#concept-formdata-entry-list>
    entry_list: Vec<Entry>,
}

/// The value of an entry created from the arguments of `append()` or `set()`.
enum NewValue<'r> {
    String(String),
    File(File<'r>),
}

/// <https://html.spec.whatwg.org/#create-an-entry>, returning the value of the entry.
fn create_an_entry<'r>(
    scope: &'r Scope<'_>,
    value: ValueInit<'r>,
    filename: Option<String>,
) -> Result<NewValue<'r>, ExnThrown> {
    // Step 1: Set _name_ to the result of `converting` _name_ into a `scalar value string`.
    //         (Done by the conversion of the argument.)
    let blob = match value {
        // Step 2: If _value_ is a string, then set _value_ to the result of `converting` _value_
        //         into a `scalar value string`.
        //         (Done by the conversion of the argument.)
        ValueInit::USVString(_) if filename.is_some() => {
            // The overload with a file name takes a `Blob`.
            return Err(throw_type_error(
                scope,
                c"the value of a FormData entry with a filename must be a Blob",
            ));
        }
        ValueInit::USVString(string) => return Ok(NewValue::String(string)),
        ValueInit::Blob(blob) => blob,
    };
    // Step 3: Otherwise:
    let file = blob.cast::<File>().ok();
    // Step 3.1: If _value_ is not a ``File`` object, then set _value_ to a new ``File`` object,
    //           representing the same bytes, whose ``name`` attribute value is "``blob``".
    // Step 3.2: If _filename_ is given, then set _value_ to a new ``File`` object, representing the
    //           same bytes, whose ``name`` attribute is _filename_.
    let name = match (file, filename) {
        (Some(file), None) => return Ok(NewValue::File(file)),
        (_, Some(filename)) => filename,
        (None, None) => "blob".to_string(),
    };
    let last_modified = file.map(|file| file.data().last_modified);
    let (bytes, file_type) = {
        let data = blob.data();
        (data.bytes.clone(), data.r#type.clone())
    };
    File::create(scope, bytes, file_type, name, last_modified).map(NewValue::File)
    // Step 4: Return an `entry` whose `name` is _name_ and whose `value` is _value_.
}

#[webidl_methods]
impl FormData<'_> {
    /// <https://xhr.spec.whatwg.org/#dom-formdata>
    #[constructor]
    fn new(&self, scope: &Scope<'_>, form: Option<HandleValue>) -> Result<(), ExnThrown> {
        // Step 1: If _form_ is given, then:
        // `HTMLFormElement` doesn't exist in this runtime, so no value converts to it.
        if form.is_some() {
            return Err(throw_type_error(
                scope,
                c"the first argument of the FormData constructor must be undefined",
            ));
        }
        Ok(())
    }

    /// <https://xhr.spec.whatwg.org/#dom-formdata-append>
    #[method]
    fn append(
        &self,
        scope: &Scope<'_>,
        name: String,
        value: ValueInit<'_>,
        filename: Option<String>,
    ) -> Result<(), ExnThrown> {
        // Step 1: Let _value_ be _value_ if given; otherwise _blobValue_.
        // Step 2: Let _entry_ be the result of `creating an entry` with _name_, _value_, and
        //         _filename_ if given.
        let value = create_an_entry(scope, value, filename)?;
        // Step 3: `Append` _entry_ to `this`'s `entry list`.
        self.data_mut().entry_list.push(Entry {
            name,
            value: EntryValue::new(value),
        });
        Ok(())
    }

    /// <https://xhr.spec.whatwg.org/#dom-formdata-delete>
    #[method]
    fn delete(&self, name: String) {
        // The `delete(name)` method steps are to remove all `entries` whose `name` is _name_ from
        // `this`'s `entry list`.
        self.data_mut()
            .entry_list
            .retain(|entry| entry.name != name);
    }

    /// <https://xhr.spec.whatwg.org/#dom-formdata-get>
    #[method]
    fn get<'r>(&self, scope: &'r Scope<'_>, name: String) -> Result<HandleValue<'r>, ExnThrown> {
        // Step 1: If there is no `entry` whose `name` is _name_ in `this`'s `entry list`, then
        //         return null.
        // Step 2: Return the `value` of the first `entry` whose `name` is _name_ from `this`'s
        //         `entry list`.
        let data = self.data();
        match data.entry_list.iter().find(|entry| entry.name == name) {
            Some(entry) => entry.value.to_jsval(scope),
            None => Ok(HandleValue::null()),
        }
    }

    /// <https://xhr.spec.whatwg.org/#dom-formdata-getall>
    #[method]
    fn get_all<'r>(&self, scope: &'r Scope<'_>, name: String) -> Result<js::Array<'r>, ExnThrown> {
        // Step 1: If there is no `entry` whose `name` is _name_ in `this`'s `entry list`, then
        //         return the empty list.
        // Step 2: Return the `values` of all `entries` whose `name` is _name_, in order, from
        //         `this`'s `entry list`.
        let values = self
            .data()
            .entry_list
            .iter()
            .filter(|entry| entry.name == name)
            .map(|entry| entry.value.to_jsval(scope))
            .collect::<Result<Vec<_>, _>>()?;
        js::Array::with_contents(scope, &values)
    }

    /// <https://xhr.spec.whatwg.org/#dom-formdata-has>
    #[method]
    fn has(&self, name: String) -> bool {
        // The `has(name)` method steps are to return true if there is an `entry` whose `name` is
        // _name_ in `this`'s `entry list`; otherwise false.
        self.data()
            .entry_list
            .iter()
            .any(|entry| entry.name == name)
    }

    /// <https://xhr.spec.whatwg.org/#dom-formdata-set>
    #[method]
    fn set(
        &self,
        scope: &Scope<'_>,
        name: String,
        value: ValueInit<'_>,
        filename: Option<String>,
    ) -> Result<(), ExnThrown> {
        // Step 1: Let _value_ be _value_ if given; otherwise _blobValue_.
        // Step 2: Let _entry_ be the result of `creating an entry` with _name_, _value_, and
        //         _filename_ if given.
        let value = create_an_entry(scope, value, filename)?;
        let mut data = self.data_mut();
        let list = &mut data.entry_list;
        match list.iter().position(|entry| entry.name == name) {
            // Step 3: If there are `entries` in `this`'s `entry list` whose `name` is _name_, then
            //         `replace` the first such `entry` with _entry_ and `remove` the others.
            Some(first) => {
                list[first].value = EntryValue::new(value);
                let mut index = 0;
                list.retain(|entry| {
                    index += 1;
                    index - 1 <= first || entry.name != name
                });
            }
            // Step 4: Otherwise, `append` _entry_ to `this`'s `entry list`.
            None => list.push(Entry {
                name,
                value: EntryValue::new(value),
            }),
        }
        Ok(())
    }

    /// <https://webidl.spec.whatwg.org/#js-iterable>: `entries`.
    #[method]
    fn entries<'r>(&self, scope: &'r Scope<'_>) -> Result<FormDataIterator<'r>, ExnThrown> {
        // Return a newly created `default iterator object` for _definition_, with _jsValue_ as
        // its `target`, "`key+value`" as its `kind`, and `index` set to 0.
        FormDataIterator::new(scope, *self, IterationKind::KeyValue)
    }

    /// <https://webidl.spec.whatwg.org/#js-iterable>: `keys`.
    #[method]
    fn keys<'r>(&self, scope: &'r Scope<'_>) -> Result<FormDataIterator<'r>, ExnThrown> {
        // Return a newly created `default iterator object` for _definition_, with _jsValue_ as
        // its `target`, "`key`" as its `kind`, and `index` set to 0.
        FormDataIterator::new(scope, *self, IterationKind::Key)
    }

    /// <https://webidl.spec.whatwg.org/#js-iterable>: `values`.
    #[method]
    fn values<'r>(&self, scope: &'r Scope<'_>) -> Result<FormDataIterator<'r>, ExnThrown> {
        // Return a newly created `default iterator object` for _definition_, with _jsValue_ as
        // its `target`, "`value`" as its `kind`, and `index` set to 0.
        FormDataIterator::new(scope, *self, IterationKind::Value)
    }

    /// <https://webidl.spec.whatwg.org/#js-iterable>: `forEach`.
    #[method]
    fn for_each(
        &self,
        scope: &Scope<'_>,
        callback: Callable<'_>,
        this_arg: Option<HandleValue>,
    ) -> Result<(), ExnThrown> {
        let this_arg = this_arg.unwrap_or(HandleValue::undefined());
        js::iteration::for_each_pair(scope, *self, callback, this_arg, |i| {
            let data = self.data();
            let Some(entry) = data.entry_list.get(i) else {
                return Ok(None);
            };
            let name = entry.name.as_str().to_jsval_throwing(scope)?;
            Ok(Some((name, entry.value.to_jsval(scope)?)))
        })
    }
}

impl FormData<'_> {
    /// The [`multipart/form-data` encoding] of the entry list, and its MIME type.
    ///
    /// [`multipart/form-data` encoding]: https://html.spec.whatwg.org/#multipart/form-data-encoding-algorithm
    pub(crate) fn to_multipart(self, scope: &Scope<'_>) -> Result<(Vec<u8>, String), ExnThrown> {
        let data = self.data();
        let mut serializer = Serializer::new();
        let serialize = || {
            for entry in &data.entry_list {
                match &entry.value {
                    EntryValue::String(value) => serializer.append_text(&entry.name, value)?,
                    EntryValue::File(file) => {
                        let file = file.get(scope);
                        let file = file.data();
                        serializer.append_file(
                            &entry.name,
                            &file.name,
                            &file.parent.r#type,
                            &file.parent.bytes,
                        )?;
                    }
                }
            }
            serializer.finish()
        };
        serialize().map_err(|_| {
            js::exception::report_out_of_memory(scope);
            ExnThrown
        })
    }

    /// The `convertBytesToJSValue` steps of <https://fetch.spec.whatwg.org/#dom-body-formdata>.
    pub(crate) fn from_body<'r>(
        scope: &'r Scope<'_>,
        bytes: &Bytes,
        mime_type: Option<&Mime>,
    ) -> Result<FormData<'r>, ExnThrown> {
        // Step 1: Let _mimeType_ be the result of `get the MIME type` with `this`.
        // Step 2: If _mimeType_ is non-null, then switch on _mimeType_’s `essence` and run the
        //     corresponding steps:
        match mime_type {
            Some(mime_type) if mime_type.matches("multipart", "form-data") => {
                // Step 2 "`multipart/form-data`".1: Parse _bytes_, using the value of the
                //     `boundary` parameter from _mimeType_, per the rules set forth in Returning
                //     Values from Forms: multipart/form-data. `[RFC7578]`
                // Step 2 "`multipart/form-data`".2: If that fails for some reason, then `throw` a
                //     `TypeError`.
                let parts = mime_type
                    .get_parameter("boundary")
                    .ok_or("the Content-Type has no boundary")
                    .and_then(|boundary| multipart::parse(bytes, boundary))
                    .map_err(|reason| {
                        js::error::TypeError(format!("Failed to parse body as FormData: {reason}"))
                            .throw(scope)
                    })?;
                // Step 2 "`multipart/form-data`".3: Return a new `FormData`` object, appending each
                //     `entry`, resulting from the parsing operation, to its `entry list`.
                let form_data = Self::empty(scope)?;
                for part in parts {
                    let value = match part.value {
                        PartValue::Text(text) => NewValue::String(text),
                        PartValue::File {
                            filename,
                            content_type,
                            bytes,
                        } => NewValue::File(File::create(
                            scope,
                            bytes,
                            web_files::blob::normalize_type(&content_type),
                            filename,
                            None,
                        )?),
                    };
                    form_data.data_mut().entry_list.push(Entry {
                        name: part.name,
                        value: EntryValue::new(value),
                    });
                }
                Ok(form_data)
            }
            Some(mime_type) if mime_type.matches("application", "x-www-form-urlencoded") => {
                // Step 2 "`application/x-www-form-urlencoded`".1: Let _entries_ be the result of
                //     `parsing` _bytes_.
                let entries = web_url::algorithms::urlencoded_parse(bytes);
                // Step 2 "`application/x-www-form-urlencoded`".2: Return a new ``FormData`` object
                //     whose `entry list` is _entries_.
                let form_data = Self::empty(scope)?;
                form_data
                    .data_mut()
                    .entry_list
                    .extend(entries.into_iter().map(|(name, value)| Entry {
                        name,
                        value: EntryValue::String(value),
                    }));
                Ok(form_data)
            }
            // Step 3: `Throw` a ``TypeError``.
            _ => Err(throw_type_error(
                scope,
                c"Failed to parse body as FormData: the Content-Type is neither \
                  multipart/form-data nor application/x-www-form-urlencoded",
            )),
        }
    }

    /// A new `FormData` object without entries.
    fn empty<'r>(scope: &'r Scope<'_>) -> Result<FormData<'r>, ExnThrown> {
        js::class::create_instance_with::<FormDataImpl>(scope, |_| FormDataImpl {
            entry_list: Vec::new(),
        })
    }
}

/// <https://webidl.spec.whatwg.org/#dfn-default-iterator-object>
#[webidl_interface(hidden, name = "FormData Iterator")]
pub struct FormDataIterator {
    /// The `FormData` object being iterated.
    form_data: Heap<FormDataImpl>,
    /// Current position in the entry list.
    index: usize,
    #[no_trace]
    kind: IterationKind,
}

#[webidl_methods]
impl FormDataIterator {
    fn new(form_data: FormData, kind: IterationKind) -> Self {
        Self {
            form_data: Heap::from(form_data),
            index: 0,
            kind,
        }
    }

    /// <https://webidl.spec.whatwg.org/#es-iterator-prototype-next>
    #[method]
    fn next<'a>(&self, scope: &'a Scope<'a>) -> Result<Object<'a>, ExnThrown> {
        // Steps 1-5: Implemented in `#[method]`.
        // Step 6: Let _index_ be _object_'s `index`.
        let index = self.data().index;
        // Step 7: Let _kind_ be _object_'s `kind`.
        let kind = self.data().kind;
        // Step 8: Let _values_ be _object_'s `target`'s `value pairs to iterate over`.
        let form_data = self.data().form_data.get(scope);
        let data = form_data.data();
        // Step 9: Let _len_ be the length of _values_.
        // Step 10: If _index_ is greater than or equal to _len_, then return
        //          CreateIteratorResultObject(undefined, true).
        // Step 11: Let _pair_ be the entry in _values_ at index _index_.
        let Some(entry) = data.entry_list.get(index) else {
            return create_iter_result(scope, HandleValue::undefined(), true);
        };
        // Step 12: Set _object_'s index to _index_ + 1.
        self.data_mut().index = index + 1;
        // Step 13: Return the `iterator result` for _pair_ and _kind_.
        let value = entry.value.to_jsval(scope)?;
        pair_iterator_result(scope, entry.name.as_str(), value, kind)
    }
}

pub(crate) fn add_to_global(scope: &Scope<'_>, global: Object<'_>) {
    FormData::add_to_global(scope, global);
    // `FormData.prototype[Symbol.iterator]` is `entries`.
    js::class::add_symbol_alias::<FormDataImpl>(
        scope,
        c"entries",
        js::native::SymbolCode::iterator,
    );
    FormDataIterator::add_to_global(scope, global);
    js::class::inherit_from_iterator_prototype::<FormDataIteratorImpl>(scope)
        .expect("setting a class prototype's prototype can only fail due to OOM");
}
