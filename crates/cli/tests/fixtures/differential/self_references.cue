self: "shadowed"

result: {
    outer: self
    viaReserved: __self.outer
    nested: {
        let X = __self
        y: X.z
        z: "nested"
    }
    shorthand: a: __self.b
    shorthand: b: 1
}
