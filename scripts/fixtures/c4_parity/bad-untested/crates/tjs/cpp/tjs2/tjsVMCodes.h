enum tTJSVMCodes {
    VM_CONST,
    VM_ADD,
    TJS_NORMAL_AND_PROPERTY_ACCESSER(VM_INC)
    __VM_LAST
};

inline constexpr std::array<tTJSVMOpLayout, __VM_LAST> MakeVMOpLayouts() {
    std::array<tTJSVMOpLayout, __VM_LAST> table{};
    table[VM_CONST] = detail::VMOpLayout({tTJSVMArgKind::Reg, tTJSVMArgKind::Reg});
    table[VM_ADD] = detail::VMOpLayout({tTJSVMArgKind::Reg, tTJSVMArgKind::Reg});
    TJS_VM_INCDEC_FAMILY(VM_INC);
    return table;
}
