// A fixture source: the global object's construction of the class objects.
dsp = new tTJSNC_Holder();
val = tTJSVariant(dsp, nullptr);
dsp->Release();
Global->PropSet(TJS_MEMBERENSURE, TJS_W("Holder"), nullptr, &val, Global);

dsp = holder = new tTJSNC_Holder();
val = tTJSVariant(dsp, nullptr);
dsp->Release();
dsp = new tTJSNC_Inner();
val = tTJSVariant(dsp, nullptr);
dsp->Release();
holder->PropSet(TJS_MEMBERENSURE, TJS_W("Inner"), nullptr, &val, holder);
