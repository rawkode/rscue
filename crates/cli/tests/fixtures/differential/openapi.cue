import (
	"encoding/openapi"
)

config: openapi.#Config & {
	version: "3.0.0"
	info: {
		title:   "Catalog API"
		version: "1.2.0"
		contact: email: "test@example.com"
	}
}
schema: {
	// A category with a stable code.
	#Category: {
		code:  string
		state: "draft" | "active" | "hidden"
	}
	#Product: {
		name!: string
		// Available stock, when known.
		count?:   int & >=0 & <=500
		tags:     [...string]
		category: #Category
		enabled:  *true | bool
	}
}
result: {
	refs:   openapi.MarshalSchema(config, schema)
	inline: openapi.MarshalSchema(config & {expandReferences: true}, schema)
}
