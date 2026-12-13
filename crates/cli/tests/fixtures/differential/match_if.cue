package example

#Conditional: matchIf({x!: >2}, {y!: 5}, {y!: 1})
result: {
    upper: #Conditional & {x: 10, y: 5}
    lower: #Conditional & {x: 2, y: 1}
    absent: #Conditional & {y: 1}
    value: "abc" & matchIf(int, >0, string)
    nested: matchIf(string, "text", matchN(1, [int, bool])) & 42
    unchanged: matchIf({added: 1}, {more: 2}, _) & {}
    closed: matchIf({x: 1}, {}, int) & close({})
    optional: matchIf({x: 1}, {}, int) & {x?: string}
    defaults: matchIf({x: 2}, int, {}) & {x: *1 | 2}
}
