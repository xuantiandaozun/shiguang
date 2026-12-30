package devicerelay

import (
	"bytes"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strings"

	"golang.org/x/crypto/blake2b"
)

// Same public key as the desktop updater. Only product-specific signed manifests are accepted.
const releasePublicKey = "untrusted comment: minisign public key: 3DC4B567B010B6B3\nRWSzthCwZ7XEPdoYCnz1yBPIpSB4TMXe/pkg9c3NZF8gDc51ClyI2VA6\n"

const (
	releaseProduct = "shiguang-device-windows-x86_64"
	maxReleaseSize = 134217728 // 128 MiB
)

type Release struct {
	Product string `json:"product"`
	Version string `json:"version"`
	SHA256  string `json:"sha256"`
	Size    uint64 `json:"size"`
}

type minisignPublicKey struct {
	keyID  [8]byte
	pubKey ed25519.PublicKey
}

type minisignSignature struct {
	prehashed      bool
	keyID          [8]byte
	sig            [64]byte
	trustedComment string
	globalSig      [64]byte
}

func decodeMinisignPublicKey(encoded string) (*minisignPublicKey, error) {
	lines := splitMinisignLines(encoded)
	if len(lines) < 2 {
		return nil, errors.New("invalid minisign public key format")
	}
	if !strings.HasPrefix(lines[0], "untrusted comment:") {
		return nil, errors.New("missing minisign public key untrusted comment")
	}
	raw, err := base64.StdEncoding.DecodeString(strings.TrimSpace(lines[1]))
	if err != nil {
		return nil, fmt.Errorf("invalid minisign public key base64: %w", err)
	}
	if len(raw) != 42 {
		return nil, fmt.Errorf("invalid minisign public key length: %d", len(raw))
	}
	if raw[0] != 'E' || raw[1] != 'd' {
		return nil, errors.New("unsupported minisign public key algorithm")
	}
	pk := &minisignPublicKey{
		pubKey: make(ed25519.PublicKey, ed25519.PublicKeySize),
	}
	copy(pk.keyID[:], raw[2:10])
	copy(pk.pubKey, raw[10:42])
	return pk, nil
}

func decodeMinisignSignature(sigText string) (*minisignSignature, error) {
	lines := splitMinisignLines(sigText)
	if len(lines) < 4 {
		return nil, errors.New("invalid minisign signature format")
	}
	if !strings.HasPrefix(lines[0], "untrusted comment:") {
		return nil, errors.New("missing minisign untrusted comment")
	}
	rawSig, err := base64.StdEncoding.DecodeString(strings.TrimSpace(lines[1]))
	if err != nil {
		return nil, fmt.Errorf("invalid minisign signature base64: %w", err)
	}
	if len(rawSig) != 74 {
		return nil, fmt.Errorf("invalid minisign signature length: %d", len(rawSig))
	}

	var prehashed bool
	switch {
	case rawSig[0] == 'E' && rawSig[1] == 'D':
		prehashed = true
	case rawSig[0] == 'E' && rawSig[1] == 'd':
		prehashed = false
	default:
		return nil, errors.New("unsupported minisign signature algorithm")
	}

	const trustedPrefix = "trusted comment: "
	if !strings.HasPrefix(lines[2], trustedPrefix) {
		return nil, errors.New("missing minisign trusted comment")
	}
	trustedComment := lines[2][len(trustedPrefix):]

	rawGlobal, err := base64.StdEncoding.DecodeString(strings.TrimSpace(lines[3]))
	if err != nil {
		return nil, fmt.Errorf("invalid minisign global signature base64: %w", err)
	}
	if len(rawGlobal) != 64 {
		return nil, fmt.Errorf("invalid minisign global signature length: %d", len(rawGlobal))
	}

	sig := &minisignSignature{
		prehashed:      prehashed,
		trustedComment: trustedComment,
	}
	copy(sig.keyID[:], rawSig[2:10])
	copy(sig.sig[:], rawSig[10:74])
	copy(sig.globalSig[:], rawGlobal)
	return sig, nil
}

func splitMinisignLines(s string) []string {
	s = strings.ReplaceAll(s, "\r\n", "\n")
	s = strings.TrimRight(s, "\n")
	return strings.Split(s, "\n")
}

// VerifyMinisign verifies a raw minisign signature text against data using the given minisign public key text.
// Accepts both prehashed ("ED", BLAKE2b-512) and legacy ("Ed") signature formats.
func VerifyMinisign(publicKeyText string, data []byte, sigText string) error {
	pk, err := decodeMinisignPublicKey(publicKeyText)
	if err != nil {
		return err
	}
	sig, err := decodeMinisignSignature(sigText)
	if err != nil {
		return err
	}
	if sig.keyID != pk.keyID {
		return errors.New("minisign key id mismatch")
	}

	var payload []byte
	if sig.prehashed {
		sum := blake2b.Sum512(data)
		payload = sum[:]
	} else {
		payload = data
	}
	if !ed25519.Verify(pk.pubKey, payload, sig.sig[:]) {
		return errors.New("minisign signature verification failed")
	}

	globalMsg := make([]byte, 0, len(sig.sig)+len(sig.trustedComment))
	globalMsg = append(globalMsg, sig.sig[:]...)
	globalMsg = append(globalMsg, sig.trustedComment...)
	if !ed25519.Verify(pk.pubKey, globalMsg, sig.globalSig[:]) {
		return errors.New("minisign global signature verification failed")
	}
	return nil
}

// VerifyRelease verifies a base64-encoded minisign signature and validates the release manifest.
func VerifyRelease(manifest, signature string) (*Release, error) {
	return verifyReleaseWithKey(releasePublicKey, manifest, signature)
}

func verifyReleaseWithKey(publicKeyText, manifest, signature string) (*Release, error) {
	decoded, err := base64.StdEncoding.DecodeString(strings.TrimSpace(signature))
	if err != nil {
		return nil, fmt.Errorf("invalid signature base64: %w", err)
	}
	if err := VerifyMinisign(publicKeyText, []byte(manifest), string(decoded)); err != nil {
		return nil, err
	}

	dec := json.NewDecoder(bytes.NewReader([]byte(manifest)))
	dec.DisallowUnknownFields()
	var meta Release
	if err := dec.Decode(&meta); err != nil {
		return nil, fmt.Errorf("invalid release manifest: %w", err)
	}
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return nil, errors.New("unexpected trailing data in release manifest")
	}

	if meta.Product != releaseProduct || meta.Size < 1 || meta.Size > maxReleaseSize || len(meta.SHA256) != 64 {
		return nil, errors.New("设备更新清单无效")
	}
	if !isValidSemVer(meta.Version) {
		return nil, errors.New("invalid semver version")
	}
	return &meta, nil
}

// isValidSemVer validates SemVer 2.0.0 strings matching Rust's semver::Version::parse.
func isValidSemVer(v string) bool {
	if v == "" {
		return false
	}
	// Split optional +build
	coreAndPre := v
	if idx := strings.IndexByte(v, '+'); idx >= 0 {
		build := v[idx+1:]
		if !isValidSemVerIdentifiers(build, false) {
			return false
		}
		coreAndPre = v[:idx]
	}
	// Split optional -prerelease
	core := coreAndPre
	if idx := strings.IndexByte(coreAndPre, '-'); idx >= 0 {
		pre := coreAndPre[idx+1:]
		if !isValidSemVerIdentifiers(pre, true) {
			return false
		}
		core = coreAndPre[:idx]
	}
	parts := strings.Split(core, ".")
	if len(parts) != 3 {
		return false
	}
	for _, p := range parts {
		if !isValidSemVerNumeric(p) {
			return false
		}
	}
	return true
}

func isValidSemVerNumeric(s string) bool {
	if s == "" || (len(s) > 1 && s[0] == '0') {
		return false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return true
}

func isValidSemVerIdentifiers(s string, checkNumericLeadingZero bool) bool {
	if s == "" {
		return false
	}
	for _, part := range strings.Split(s, ".") {
		if part == "" {
			return false
		}
		allDigits := true
		for i := 0; i < len(part); i++ {
			c := part[i]
			isDigit := c >= '0' && c <= '9'
			isAlpha := (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z')
			if !isDigit && !isAlpha && c != '-' {
				return false
			}
			if !isDigit {
				allDigits = false
			}
		}
		if checkNumericLeadingZero && allDigits && len(part) > 1 && part[0] == '0' {
			return false
		}
	}
	return true
}
