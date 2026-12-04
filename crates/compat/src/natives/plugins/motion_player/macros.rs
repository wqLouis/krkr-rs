//! Callback-shape macros for the `motion_player` native surface.
//!
//! Every registered member is a `native_seam` function with a uniform
//! `Variant` / `ObjectError` signature; these macros expand a one-line
//! closure into the matching member function so the member tables stay readable.

/// Generate a `f64` property getter.
#[macro_export]
macro_rules! mp_get_real {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &$ty,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            Ok(::tjs::vm::runtime::variant::Variant::Real(($f)(payload)))
        }
    };
}

/// Generate a `f64` property setter.
#[macro_export]
macro_rules! mp_set_real {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &mut $ty,
            value: &::tjs::vm::runtime::variant::Variant,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            ($f)(payload, $crate::native_util::variant_f64(value));
            Ok(::tjs::vm::runtime::variant::Variant::Void)
        }
    };
}

/// Generate an integer property getter.
#[macro_export]
macro_rules! mp_get_int {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &$ty,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            Ok(::tjs::vm::runtime::variant::Variant::Integer(($f)(payload)))
        }
    };
}

/// Generate an integer property setter.
#[macro_export]
macro_rules! mp_set_int {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &mut $ty,
            value: &::tjs::vm::runtime::variant::Variant,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            ($f)(payload, $crate::native_util::variant_i64(value));
            Ok(::tjs::vm::runtime::variant::Variant::Void)
        }
    };
}

/// Generate a boolean property getter.
#[macro_export]
macro_rules! mp_get_bool {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &$ty,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            Ok(::tjs::vm::runtime::variant::Variant::Integer(i64::from(
                ($f)(payload),
            )))
        }
    };
}

/// Generate a boolean property setter.
#[macro_export]
macro_rules! mp_set_bool {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &mut $ty,
            value: &::tjs::vm::runtime::variant::Variant,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            ($f)(payload, $crate::native_util::variant_bool(value));
            Ok(::tjs::vm::runtime::variant::Variant::Void)
        }
    };
}

/// Generate a string property getter.
#[macro_export]
macro_rules! mp_get_string {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &$ty,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            Ok(::tjs::vm::runtime::variant::Variant::String(
                ::tjs::vm::runtime::string::TjsString::from(($f)(payload)),
            ))
        }
    };
}

/// Generate a string property setter.
#[macro_export]
macro_rules! mp_set_string {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            payload: &mut $ty,
            value: &::tjs::vm::runtime::variant::Variant,
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            ($f)(payload, $crate::native_util::variant_string(value));
            Ok(::tjs::vm::runtime::variant::Variant::Void)
        }
    };
}

/// Generate a `void`-returning instance method.
#[macro_export]
macro_rules! mp_method_void {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            engine: *mut ::std::ffi::c_void,
            inst: &mut $ty,
            arguments: &[::tjs::vm::runtime::variant::Variant],
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            $crate::natives::plugins::motion_player::helpers::method_void::<$ty>(
                engine, inst, arguments, $f,
            )
        }
    };
}

/// Generate an integer-returning instance method.
#[macro_export]
macro_rules! mp_method_int {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            engine: *mut ::std::ffi::c_void,
            inst: &mut $ty,
            arguments: &[::tjs::vm::runtime::variant::Variant],
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            $crate::natives::plugins::motion_player::helpers::method_int::<$ty>(
                engine, inst, arguments, $f,
            )
        }
    };
}

/// Generate a `f64`-returning instance method.
#[macro_export]
macro_rules! mp_method_real {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            engine: *mut ::std::ffi::c_void,
            inst: &mut $ty,
            arguments: &[::tjs::vm::runtime::variant::Variant],
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            $crate::natives::plugins::motion_player::helpers::method_real::<$ty>(
                engine, inst, arguments, $f,
            )
        }
    };
}

/// Generate a boolean-returning instance method.
#[macro_export]
macro_rules! mp_method_bool {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            engine: *mut ::std::ffi::c_void,
            inst: &mut $ty,
            arguments: &[::tjs::vm::runtime::variant::Variant],
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            $crate::natives::plugins::motion_player::helpers::method_bool::<$ty>(
                engine, inst, arguments, $f,
            )
        }
    };
}

/// Generate a string-returning instance method.
#[macro_export]
macro_rules! mp_method_string {
    ($name:ident, $ty:ty, $f:expr) => {
        fn $name(
            engine: *mut ::std::ffi::c_void,
            inst: &mut $ty,
            arguments: &[::tjs::vm::runtime::variant::Variant],
        ) -> ::std::result::Result<
            ::tjs::vm::runtime::variant::Variant,
            ::tjs::vm::runtime::object::ObjectError,
        > {
            $crate::natives::plugins::motion_player::helpers::method_string::<$ty>(
                engine, inst, arguments, $f,
            )
        }
    };
}
