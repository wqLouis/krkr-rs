class iTJSDispatch2 {
public:
    virtual tjs_error FuncCall( // call
        tjs_uint32 flag
        ) = 0;
    virtual tjs_error PropGet( // read
        tjs_uint32 flag
        ) = 0;
    virtual tjs_error PropSet( // write
        tjs_uint32 flag
        ) = 0;
};
