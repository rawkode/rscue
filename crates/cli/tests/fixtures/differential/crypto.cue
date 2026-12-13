import (
	"crypto/ed25519"
	"crypto/hmac"
	"crypto/sha1"
	"encoding/hex"
)

// RFC 8032, section 7.1, test 1.
let key = hex.Decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
let sig = hex.Decode("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b")
result: {
	verified:  ed25519.Valid(key, "", sig)
	modified:  ed25519.Valid(key, "x", sig)
	truncated: ed25519.Valid(key, "", sig[:32])
	hash:      sha1.Sum("CUE")
	hmacs: [for h in [hmac.MD5, hmac.SHA1, hmac.SHA224, hmac.SHA256, hmac.SHA384, hmac.SHA512, hmac.SHA512_224, hmac.SHA512_256] {
		hmac.Sign(h, 'k\xff', "message")
	}]
}
