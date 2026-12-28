use std::ffi::c_void;
use std::ptr::null_mut;
use windows_sys::core::{GUID, HRESULT};

pub struct Object(pub *mut c_void);

impl Object {
    pub fn from(result: HRESULT, pointer: *mut c_void) -> Option<Object> {
        (result >= 0 && !pointer.is_null()).then(|| Object(pointer))
    }

    /// # Safety
    ///
    /// `F` has to be the type of that method.
    pub unsafe fn method<F: Copy>(&self, place: usize) -> F {
        unsafe {
            let table = *(self.0 as *const *const *const c_void);
            std::mem::transmute_copy::<*const c_void, F>(&*table.add(place))
        }
    }

    pub fn cast(&self, id: &GUID) -> Option<Object> {
        type Query = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        let mut out = null_mut();
        let result = unsafe { self.method::<Query>(0)(self.0, id, &mut out) };
        Object::from(result, out)
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        unsafe { self.method::<Release>(2)(self.0) };
    }
}
