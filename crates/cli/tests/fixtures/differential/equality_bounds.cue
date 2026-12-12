@experiment(structcmp)

result: {
    scalar: ==1 & 1.0
    bool:   ==true & true
    list:   [1, 2] & ==[1, 2]
    obj:    =={b: [1], a: 1} & {a: 1, b: [1]}
    diff:   !={b: [1]} & {b: [2]}
}
