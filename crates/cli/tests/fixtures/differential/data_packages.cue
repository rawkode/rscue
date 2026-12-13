import (
	"text/tabwriter"
	"encoding/toml"
)

let doc = {
	title:          "example"
	"dotted.label": 1
	empty:          {}
	nested:         {query: "O'Reilly", servers: [{name: "first"}, {name: "second", ports: [80, 443]}]}
	num:            1.25
	choice:         string | *"default"
	ignored?:       string
	binary:         'abc'
	nothing:        null
}
result: {
	document: toml.Marshal(doc)
	value:    toml.Unmarshal(toml.Marshal(doc))
	rows:     tabwriter.Write(["a\tb\tc", "aaa\tbb\tvv"])
	text:     tabwriter.Write("é\tあ\nalpha\tβ\tb\nb\tcc\tc")
}
