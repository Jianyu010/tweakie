//! Shared Windows late-bound `IDispatch` helpers for the live editor adapters (#234–#235).
//!
//! Late binding keeps each adapter dependent on only the property names it reads, without a
//! generated type library. The helpers here attach to an already-running automation server
//! (`GetActiveObject`) and read properties or call methods; the one property put,
//! [`Object::put_text`], exists only for the Word edit channel's `Range.Text` write. There is no
//! `CoCreateInstance` and no Open/Save/Close/Activate path, so an adapter using these helpers can
//! never start an app or otherwise change a document.

#[cfg(windows)]
pub(crate) use binding::{Object, Session, attach_clsid, attach_progid, check, check_op};

#[cfg(windows)]
mod binding {
    use std::time::Instant;

    use common::Cancel;
    use contracts::{Issue, IssueKind};
    use windows::Win32::System::Com::{
        CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, DISPATCH_FLAGS,
        DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS, IDispatch,
    };
    use windows::Win32::System::Ole::{DISPID_PROPERTYPUT, GetActiveObject};
    use windows::Win32::System::Variant::{
        VARIANT, VT_BOOL, VT_BSTR, VT_DISPATCH, VT_EMPTY, VT_I2, VT_I4, VT_NULL, VariantClear,
    };
    use windows::core::{BSTR, GUID, IUnknown, Interface, PCWSTR};

    /// `IID_NULL` is not exported by the generated bindings; IDispatch uses it for the
    /// property/method interface when late binding.
    const IID_NULL: GUID = GUID::zeroed();

    // A closed app is the normal "no live position" case, not a failure.
    const MK_E_UNAVAILABLE: i32 = 0x8004_01E3u32 as i32;
    const REGDB_E_CLASSNOTREG: i32 = 0x8004_0154u32 as i32;

    /// An STA apartment for one worker. Automation objects are apartment-bound.
    pub(crate) struct Session;

    impl Session {
        pub(crate) fn enter(label: &str) -> Result<Self, Issue> {
            // SAFETY: the worker thread owns this STA until the guard drops.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!("{label} COM could not initialize an STA apartment: {error}"),
                    )
                })?;
            Ok(Self)
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    /// Attach to an already-running server by CLSID. `None` means the app is not running.
    pub(crate) fn attach_clsid(clsid: &GUID, label: &'static str) -> Result<Option<Object>, Issue> {
        let mut running: Option<IUnknown> = None;
        match unsafe { GetActiveObject(clsid, None, &mut running) } {
            Ok(()) => {}
            Err(error) if is_not_running(&error) => return Ok(None),
            Err(error) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{label} COM could not attach to the running app (HRESULT {:#010x})",
                        error.code().0 as u32
                    ),
                ));
            }
        }
        let running = running.ok_or_else(|| {
            Issue::new(
                IssueKind::Failed,
                format!("{label} COM returned no running instance"),
            )
        })?;
        let dispatch: IDispatch = running.cast().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "{label} COM did not expose IDispatch (HRESULT {:#010x})",
                    error.code().0 as u32
                ),
            )
        })?;
        Ok(Some(Object::from_dispatch(dispatch, label)))
    }

    /// Attach to an already-running server by its ProgID. A missing ProgID means the app is not
    /// installed, which is the same normal "no live position" case as a closed app.
    pub(crate) fn attach_progid(
        progid: &str,
        label: &'static str,
    ) -> Result<Option<Object>, Issue> {
        let wide: Vec<u16> = progid.encode_utf16().chain(std::iter::once(0)).collect();
        let clsid = match unsafe { CLSIDFromProgID(PCWSTR(wide.as_ptr())) } {
            Ok(clsid) => clsid,
            Err(error) if is_not_running(&error) => return Ok(None),
            Err(error) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{label} COM could not resolve {progid} (HRESULT {:#010x})",
                        error.code().0 as u32
                    ),
                ));
            }
        };
        attach_clsid(&clsid, label)
    }

    pub(crate) fn is_not_running(error: &windows::core::Error) -> bool {
        matches!(error.code().0, MK_E_UNAVAILABLE | REGDB_E_CLASSNOTREG)
    }

    /// A value read from one IDispatch call. COM objects are cloned (AddRef) before the result
    /// variant is cleared.
    pub(crate) enum Value {
        Empty,
        Int(i32),
        Bool(bool),
        Text(String),
        Object(Object),
        /// A COM type the adapter does not convert, such as a floating-point number. Callers
        /// that only need to know whether a property holds anything can treat it as present.
        Other,
    }

    /// One automation object. It lives and dies on the worker's STA thread.
    #[derive(Clone)]
    pub(crate) struct Object {
        dispatch: IDispatch,
        label: &'static str,
    }

    impl Object {
        fn from_dispatch(dispatch: IDispatch, label: &'static str) -> Self {
            Self { dispatch, label }
        }

        pub(crate) fn object(&self, name: &str) -> Result<Self, Issue> {
            match self.object_or_missing(name)? {
                Some(object) => Ok(object),
                None => Err(self.type_issue(name, "an object")),
            }
        }

        /// A property that holds an object, treating a missing value as `None`: Excel returns
        /// `Nothing` for `Range.Dependents`/`Range.Precedents` when there is no such range,
        /// which is a normal empty answer rather than a failed read.
        pub(crate) fn object_or_missing(&self, name: &str) -> Result<Option<Self>, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Object(object) => Ok(Some(object)),
                Value::Empty => Ok(None),
                _ => Err(self.type_issue(name, "an object")),
            }
        }

        pub(crate) fn text(&self, name: &str) -> Result<String, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Text(text) => Ok(text),
                _ => Err(self.type_issue(name, "text")),
            }
        }

        /// Like [`Self::text`], but a missing value is the empty string rather than an error:
        /// Word reports an empty selection's `Range.Text` as an empty or missing value, and that
        /// is a normal read, not a failure.
        pub(crate) fn text_or_empty(&self, name: &str) -> Result<String, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Text(text) => Ok(text),
                Value::Empty => Ok(String::new()),
                _ => Err(self.type_issue(name, "text")),
            }
        }

        pub(crate) fn integer(&self, name: &str) -> Result<i32, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Int(value) => Ok(value),
                _ => Err(self.type_issue(name, "an integer")),
            }
        }

        /// Like [`Self::integer`], but a getter that raises the automation exception reports
        /// `Ok(None)`. Excel raises instead of returning a value for a property that does not
        /// apply, such as `Validation.Type` on a cell without a data-validation rule.
        pub(crate) fn integer_or_raised(&self, name: &str) -> Result<Option<i32>, Issue> {
            const DISP_E_EXCEPTION: u32 = 0x8002_0009;
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut []) {
                Ok(Value::Int(value)) => Ok(Some(value)),
                Ok(Value::Empty) => Ok(None),
                Ok(_) => Err(self.type_issue(name, "an integer")),
                Err(error) if error.code == Some(DISP_E_EXCEPTION) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }

        pub(crate) fn boolean(&self, name: &str) -> Result<bool, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Bool(value) => Ok(value),
                _ => Err(self.type_issue(name, "a boolean")),
            }
        }

        /// Whether a property holds nothing usable: a missing value or an empty string. Any
        /// other COM type counts as a value, so a cell's stored number behind a blank number
        /// format is not mistaken for an empty cell.
        pub(crate) fn value_is_blank(&self, name: &str) -> Result<bool, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Empty => Ok(true),
                Value::Text(text) => Ok(text.is_empty()),
                _ => Ok(false),
            }
        }

        pub(crate) fn call_object(&self, name: &str, arg: i32) -> Result<Self, Issue> {
            let mut args = [integer_argument(arg)];
            match self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, &mut args)? {
                Value::Object(object) => Ok(object),
                _ => Err(self.type_issue(name, "an object")),
            }
        }

        /// A method call with two integer arguments whose result is not used, such as
        /// `Range.SetRange(Start, End)` on a detached range copy.
        pub(crate) fn call2(&self, name: &str, first: i32, second: i32) -> Result<(), Issue> {
            let mut args = [integer_argument(second), integer_argument(first)];
            self.invoke(name, DISPATCH_METHOD, &mut args)
                .map(|_| ())
                .map_err(Into::into)
        }

        pub(crate) fn call_integer(&self, name: &str, arg: i32) -> Result<i32, Issue> {
            let mut args = [integer_argument(arg)];
            match self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, &mut args)? {
                Value::Int(value) => Ok(value),
                _ => Err(self.type_issue(name, "an integer")),
            }
        }

        /// A no-argument method whose result is not used, such as `Application.Undo`.
        pub(crate) fn call(&self, name: &str) -> Result<(), Issue> {
            self.invoke(name, DISPATCH_METHOD, &mut [])
                .map(|_| ())
                .map_err(Into::into)
        }

        /// A method with one text argument, such as `UndoRecord.StartCustomRecord(name)`.
        pub(crate) fn call_text(&self, name: &str, arg: &str) -> Result<(), Issue> {
            let mut args = [text_argument(arg)];
            self.invoke(name, DISPATCH_METHOD, &mut args)
                .map(|_| ())
                .map_err(Into::into)
        }

        /// A property or method with one text argument whose result is an object, such as
        /// `Bookmarks.Item("\page")`.
        pub(crate) fn call_text_object(&self, name: &str, arg: &str) -> Result<Self, Issue> {
            let mut args = [text_argument(arg)];
            match self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, &mut args)? {
                Value::Object(object) => Ok(object),
                _ => Err(self.type_issue(name, "an object")),
            }
        }

        /// A property or method with two integer arguments whose result is an object, such as
        /// `Document.Range(Start, End)`.
        pub(crate) fn call2_object(
            &self,
            name: &str,
            first: i32,
            second: i32,
        ) -> Result<Self, Issue> {
            let mut args = [integer_argument(second), integer_argument(first)];
            match self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, &mut args)? {
                Value::Object(object) => Ok(object),
                _ => Err(self.type_issue(name, "an object")),
            }
        }

        /// Write a text property (`DISPATCH_PROPERTYPUT`). This is the one write helper; callers
        /// gate and bound it above this layer.
        pub(crate) fn put_text(&self, name: &str, value: &str) -> Result<(), Issue> {
            let dispid = self.dispid(name)?;
            let mut arg = text_argument(value);
            let mut named = DISPID_PROPERTYPUT;
            let params = DISPPARAMS {
                rgvarg: &mut arg,
                rgdispidNamedArgs: &mut named,
                cArgs: 1,
                cNamedArgs: 1,
            };
            let outcome = unsafe {
                self.dispatch.Invoke(
                    dispid,
                    &IID_NULL,
                    0,
                    DISPATCH_PROPERTYPUT,
                    &params,
                    None,
                    None,
                    None,
                )
            };
            unsafe {
                let _ = VariantClear(&mut arg);
            }
            outcome.map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} could not write {name} (HRESULT {:#010x})",
                        self.label,
                        error.code().0 as u32
                    ),
                )
            })?;
            Ok(())
        }

        fn dispid(&self, name: &str) -> Result<i32, Issue> {
            let mut dispid = 0;
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let pointer = PCWSTR(wide.as_ptr());
            unsafe {
                self.dispatch
                    .GetIDsOfNames(&IID_NULL, &pointer, 1, 0, &mut dispid)
            }
            .map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} has no property named {name} (HRESULT {:#010x})",
                        self.label,
                        error.code().0 as u32
                    ),
                )
            })?;
            Ok(dispid)
        }

        fn invoke(
            &self,
            name: &str,
            flags: DISPATCH_FLAGS,
            args: &mut [VARIANT],
        ) -> Result<Value, InvokeError> {
            // Clear the arguments on the lookup-failure path too: a text argument owns a BSTR.
            let dispid = match self.dispid(name) {
                Ok(dispid) => dispid,
                Err(issue) => {
                    for arg in args {
                        unsafe {
                            let _ = VariantClear(arg);
                        }
                    }
                    return Err(issue.into());
                }
            };
            let params = DISPPARAMS {
                rgvarg: args.as_mut_ptr(),
                rgdispidNamedArgs: std::ptr::null_mut(),
                cArgs: args.len() as u32,
                cNamedArgs: 0,
            };
            let mut result = ManagedVariant::default();
            let outcome = unsafe {
                self.dispatch.Invoke(
                    dispid,
                    &IID_NULL,
                    0,
                    flags,
                    &params,
                    Some(&mut result.0),
                    None,
                    None,
                )
            };
            // Integer arguments own nothing, but clearing is still the correct contract.
            for arg in args {
                unsafe {
                    let _ = VariantClear(arg);
                }
            }
            outcome.map_err(|error| InvokeError {
                code: Some(error.code().0 as u32),
                issue: Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} could not read {name} (HRESULT {:#010x})",
                        self.label,
                        error.code().0 as u32
                    ),
                ),
            })?;
            take_value(&result, self.label).map_err(|issue| InvokeError { code: None, issue })
        }

        fn type_issue(&self, name: &str, expected: &str) -> Issue {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "{} reported {name} as something other than {expected}",
                    self.label
                ),
            )
        }
    }

    /// A failed `IDispatch` call. `code` is the HRESULT when the failure came from the call
    /// itself, so a caller can tell an automation exception from a lookup or type failure.
    struct InvokeError {
        code: Option<u32>,
        issue: Issue,
    }

    impl From<InvokeError> for Issue {
        fn from(error: InvokeError) -> Self {
            error.issue
        }
    }

    impl From<Issue> for InvokeError {
        fn from(issue: Issue) -> Self {
            Self { code: None, issue }
        }
    }

    #[derive(Default)]
    struct ManagedVariant(VARIANT);

    impl Drop for ManagedVariant {
        fn drop(&mut self) {
            unsafe {
                let _ = VariantClear(&mut self.0);
            }
        }
    }

    fn integer_argument(value: i32) -> VARIANT {
        let mut variant = VARIANT::default();
        unsafe {
            let inner = &mut *variant.Anonymous.Anonymous;
            inner.vt = VT_I4;
            inner.Anonymous.lVal = value;
        }
        variant
    }

    /// A `VT_BSTR` argument. The caller frees it with `VariantClear` after the call returns.
    fn text_argument(value: &str) -> VARIANT {
        let mut variant = VARIANT::default();
        unsafe {
            let inner = &mut *variant.Anonymous.Anonymous;
            inner.vt = VT_BSTR;
            inner.Anonymous.bstrVal = std::mem::ManuallyDrop::new(BSTR::from(value));
        }
        variant
    }

    fn take_value(value: &ManagedVariant, label: &'static str) -> Result<Value, Issue> {
        unsafe {
            let variant = &value.0.Anonymous.Anonymous;
            match variant.vt {
                VT_EMPTY | VT_NULL => Ok(Value::Empty),
                VT_BOOL => Ok(Value::Bool(variant.Anonymous.boolVal.0 != 0)),
                VT_I4 => Ok(Value::Int(variant.Anonymous.lVal)),
                VT_I2 => Ok(Value::Int(variant.Anonymous.iVal as i32)),
                VT_BSTR => Ok(Value::Text(variant.Anonymous.bstrVal.to_string())),
                VT_DISPATCH => match (*variant.Anonymous.pdispVal).clone() {
                    Some(object) => Ok(Value::Object(Object::from_dispatch(object, label))),
                    None => Ok(Value::Empty),
                },
                _ => Ok(Value::Other),
            }
        }
    }

    /// Check the deadline and cancellation between cross-process calls.
    pub(crate) fn check(
        deadline: Option<Instant>,
        cancel: &Cancel,
        label: &str,
    ) -> Result<(), Issue> {
        check_op(deadline, cancel, label, "read")
    }

    /// [`check`] for a call that is not a read, so its note names what was abandoned.
    pub(crate) fn check_op(
        deadline: Option<Instant>,
        cancel: &Cancel,
        label: &str,
        operation: &str,
    ) -> Result<(), Issue> {
        if cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                format!("the {label} live {operation} was cancelled"),
            ));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Issue::new(
                IssueKind::OverBudget,
                format!("the {label} live {operation} ran out of time"),
            ));
        }
        Ok(())
    }
}
