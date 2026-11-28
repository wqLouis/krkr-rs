// A fixture source: two registered messages, one of them wrapped.
#define TJS_MSG_DECL(name, msg)                                                \
    inline TJS::tTJSMessageHolder name(TJS_W(#name), msg);

TJS_MSG_DECL(TJSFixtureOne, TJS_W("The first fixture message"))
TJS_MSG_DECL(TJSFixtureTwo,
             TJS_W("The second fixture "
                   "message"))

#undef TJS_MSG_DECL
