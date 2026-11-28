// A fixture source: the class macro's argument on its own line.
tTJSNC_Inner::tTJSNC_Inner() : tTJSNativeClass(TJS_W("Inner")) {
    TJS_BEGIN_NATIVE_MEMBERS(
        /*TJS class name*/
        Inner)
    TJS_BEGIN_NATIVE_METHOD_DECL(/*func. name*/ next) {
        return TJS_S_OK;
    }
    TJS_END_NATIVE_METHOD_DECL(/*func. name*/ next)
    TJS_END_NATIVE_MEMBERS
}
