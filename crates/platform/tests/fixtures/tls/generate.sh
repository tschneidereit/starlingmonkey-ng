#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
#
# Generate the certificates of the TLS tests, all with the subject alternative names `localhost` and
# `127.0.0.1` unless noted. Needs OpenSSL 3.4 or later. `ca.pem`, `server.pem` and `server.key` are
# from an earlier run without this script.
#
#   root.pem          a self-signed CA
#   leaf.pem          issued by root
#   client.pem        issued by root, for client authentication only
#   expired.pem       issued by root, expired
#   future.pem        issued by root, not valid yet
#   v1.pem            issued by root, X.509 version 1, without names
#   v1-forged.pem     like v1.pem, but signed with another key
#   inter.pem         an intermediate CA issued by root
#   chain.pem         a leaf issued by inter, followed by inter
#   self.pem          self-signed, with the CA flag that `openssl req -x509` sets
#   old-root.pem      an expired self-signed CA
#   old-leaf.pem      issued by old-root
#   renewed-old.pem   an expired self-signed CA
#   renewed.pem       the same CA with the same key, not expired
#   renewed-leaf.pem  issued by renewed
#   constrained.pem   a self-signed CA that can only issue names below `example.com`
#   constrained-cn.pem  issued by constrained, with the common name `other.test` and without
#                     alternative names
#   crl.pem           root's revocation list, which revokes revoked.pem
#   comma.pem         self-signed, with a DNS name that contains a comma
#
# Every certificate uses the key `key.pem`, except the CAs, whose keys aren't kept.
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
begin=20200101000000Z
end=22000101000000Z
key() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out "$1"; }
key key.pem
for ca in root inter old-root renewed constrained; do key "$work/$ca.key"; done
names='subjectAltName=DNS:localhost,IP:127.0.0.1'
ca_ext=$'basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign'

self_signed() { # name key subject not_before not_after extensions
    openssl req -new -key "$2" -subj "$3" -out "$work/$1.csr"
    printf '%s\n' "$6" > "$work/$1.ext"
    openssl x509 -req -in "$work/$1.csr" -signkey "$2" -not_before "$4" -not_after "$5" \
        -extfile "$work/$1.ext" -out "$1.pem" 2>/dev/null
}
issue() { # name key subject issuer not_before not_after extensions
    openssl req -new -key "$2" -subj "$3" -out "$work/$1.csr"
    printf '%s\n' "$7" > "$work/$1.ext"
    openssl x509 -req -in "$work/$1.csr" -CA "$4.pem" -CAkey "$work/$4.key" -CAcreateserial \
        -CAserial "$work/$4.srl" -not_before "$5" -not_after "$6" \
        -extfile "$work/$1.ext" -out "$1.pem" 2>/dev/null
}

self_signed root "$work/root.key" "/CN=test root" $begin $end "$ca_ext"
self_signed old-root "$work/old-root.key" "/CN=old root" $begin 20210101000000Z "$ca_ext"
self_signed renewed-old "$work/renewed.key" "/CN=renewed root" $begin 20210101000000Z "$ca_ext"
self_signed renewed "$work/renewed.key" "/CN=renewed root" $begin $end "$ca_ext"
self_signed constrained "$work/constrained.key" "/CN=constrained root" $begin $end \
    "$ca_ext"$'\nnameConstraints=critical,permitted;DNS:example.com'
self_signed self key.pem "/CN=localhost" $begin $end "$names"$'\nbasicConstraints=critical,CA:TRUE'
# `subjectAltName` with the one DNS name `a.test, DNS:localhost`.
self_signed comma key.pem "/CN=comma" $begin $end \
    "subjectAltName=DER:30178215$(printf 'a.test, DNS:localhost' | xxd -p)"
issue leaf key.pem "/CN=localhost" root $begin $end "$names"
issue client key.pem "/CN=client" root $begin $end "extendedKeyUsage=clientAuth"
issue expired key.pem "/CN=localhost" root $begin 20210101000000Z "$names"
issue future key.pem "/CN=localhost" root 21000101000000Z $end "$names"
issue revoked key.pem "/CN=localhost" root $begin $end "$names"
issue inter "$work/inter.key" "/CN=test intermediate" root $begin $end "$ca_ext"
issue chain key.pem "/CN=localhost" inter $begin $end "$names"
cat inter.pem >> chain.pem
issue old-leaf key.pem "/CN=localhost" old-root $begin $end "$names"
issue renewed-leaf key.pem "/CN=localhost" renewed $begin $end "$names"
issue constrained-cn key.pem "/CN=other.test" constrained $begin $end "keyUsage=digitalSignature"

printf '[req]\ndistinguished_name = dn\n[dn]\n' > "$work/v1.cnf"
openssl req -config "$work/v1.cnf" -x509 -x509v1 -key key.pem -subj "/CN=localhost" -CA root.pem \
    -CAkey "$work/root.key" -not_before $begin -not_after $end -out v1.pem
self_signed forger key.pem "/CN=test root" $begin $end "$ca_ext"
openssl req -config "$work/v1.cnf" -x509 -x509v1 -key key.pem -subj "/CN=localhost" \
    -CA forger.pem -CAkey key.pem -not_before $begin -not_after $end -out v1-forged.pem
rm forger.pem

touch "$work/index.txt"
echo 01 > "$work/crlnumber"
cat > "$work/ca.cnf" <<CONF
[ca]
default_ca = test
[test]
database = $work/index.txt
crlnumber = $work/crlnumber
default_md = sha256
default_crl_days = 40000
certificate = root.pem
private_key = $work/root.key
crl_extensions = crl_ext
[crl_ext]
authorityKeyIdentifier = keyid:always
CONF
openssl ca -config "$work/ca.cnf" -revoke revoked.pem
openssl ca -config "$work/ca.cnf" -gencrl -out crl.pem
openssl pkcs8 -topk8 -in key.pem -out encrypted-key.pem -passout pass:secret -v2 aes-256-cbc
