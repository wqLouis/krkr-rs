// A fixture source: one native class block with a member of every kind.
tTJSNC_Holder::tTJSNC_Holder() : tTJSNativeClass(TJS_W("Holder")) {
    TJS_BEGIN_NATIVE_MEMBERS(/*TJS class name*/ Holder)
    TJS_DECL_EMPTY_FINALIZE_METHOD
    TJS_BEGIN_NATIVE_CONSTRUCTOR_DECL(/*var. name*/ _this,
                                      /*var. type*/ tTJSNI_Holder,
                                      /*TJS class name*/ Holder){
        return TJS_S_OK;
    }
    TJS_END_NATIVE_CONSTRUCTOR_DECL(/*TJS class name*/ Holder)
    TJS_BEGIN_NATIVE_METHOD_DECL(/*func. name*/ run) {
        if(numparams < 1)
            return TJS_E_BADPARAMCOUNT;
        return TJS_S_OK;
    }
    TJS_END_NATIVE_METHOD_DECL(/*func. name*/ run)
    TJS_BEGIN_NATIVE_METHOD_DECL(/*func. name*/ stamp) {
        return TJS_S_OK;
    }
    TJS_END_NATIVE_STATIC_METHOD_DECL(/*func. name*/ stamp)
    TJS_BEGIN_NATIVE_METHOD_DECL(/*func. name*/ private_note) {
        return TJS_S_OK;
    }
    TJS_END_NATIVE_HIDDEN_METHOD_DECL(/*func. name*/ private_note)
    TJS_BEGIN_NATIVE_PROP_DECL(value){
        TJS_BEGIN_NATIVE_PROP_GETTER{ *result = 1; }
        TJS_END_NATIVE_PROP_GETTER
        TJS_BEGIN_NATIVE_PROP_SETTER{ return TJS_S_OK; }
        TJS_END_NATIVE_PROP_SETTER
    }
    TJS_END_NATIVE_PROP_DECL(value)
    // A commented-out declaration is not surface.
    // TJS_BEGIN_NATIVE_METHOD_DECL(/*func. name*/ ghost) { return TJS_S_OK; }
    // TJS_END_NATIVE_METHOD_DECL(/*func. name*/ ghost)
    TJS_END_NATIVE_MEMBERS
}
