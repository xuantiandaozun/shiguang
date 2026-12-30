package crypto

import (
	"crypto/aes"
	"crypto/cipher"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"
)

const encPrefix = "enc:v1:"

type Vault struct {
	key [32]byte
}

func NewVault(key [32]byte) *Vault {
	return &Vault{key: key}
}

func (v *Vault) Encrypt(plaintext string) (string, error) {
	block, err := aes.NewCipher(v.key[:])
	if err != nil {
		return "", fmt.Errorf("初始化 AES-256-GCM 失败: %w", err)
	}
	gcm, err := cipher.NewGCM(block)
	if err != nil {
		return "", fmt.Errorf("初始化 AES-256-GCM 失败: %w", err)
	}
	nonce := make([]byte, 12)
	if _, err := rand.Read(nonce); err != nil {
		return "", fmt.Errorf("生成随机 nonce 失败: %w", err)
	}
	ciphertext := gcm.Seal(nil, nonce, []byte(plaintext), nil)
	combined := make([]byte, 12+len(ciphertext))
	copy(combined[:12], nonce)
	copy(combined[12:], ciphertext)
	return encPrefix + base64.StdEncoding.EncodeToString(combined), nil
}

func (v *Vault) Decrypt(stored string) (string, error) {
	encoded, ok := strings.CutPrefix(stored, encPrefix)
	if !ok {
		return stored, nil
	}
	combined, err := base64.StdEncoding.DecodeString(encoded)
	if err != nil {
		return "", fmt.Errorf("密文解码失败: %w", err)
	}
	if len(combined) < 13 {
		return "", errors.New("密文长度异常")
	}
	block, err := aes.NewCipher(v.key[:])
	if err != nil {
		return "", fmt.Errorf("初始化 AES-256-GCM 失败: %w", err)
	}
	gcm, err := cipher.NewGCM(block)
	if err != nil {
		return "", fmt.Errorf("初始化 AES-256-GCM 失败: %w", err)
	}
	plaintext, err := gcm.Open(nil, combined[:12], combined[12:], nil)
	if err != nil {
		return "", errors.New("解密数据失败：主密钥可能不匹配")
	}
	return string(plaintext), nil
}

func SHA256Hex(b []byte) string {
	sum := sha256.Sum256(b)
	return hex.EncodeToString(sum[:])
}

func GenerateToken(prefix string) string {
	var b [24]byte
	_, _ = rand.Read(b[:])
	return prefix + "_" + hex.EncodeToString(b[:])
}
