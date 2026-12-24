#!/bin/sh
# Ephemeral credentials for the isolated demo, not a production issuer.
# Use a new directory, never overwrite credentials supplied by the operator.
set -eu
umask 077
out=$1
mkdir "$out"
cd "$out"
mkdir issuer
cd issuer
openssl req -new -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
  -subj /CN=aios-test-root -keyout ca.key -out ca.crt \
  -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign
openssl x509 -in ca.crt -outform DER -out ca.der
for name in edge control other; do
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -subj "/CN=$name.test" -keyout "$name.key" -out "$name.csr"
  printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'keyUsage=critical,digitalSignature' \
    'extendedKeyUsage=serverAuth,clientAuth' "subjectAltName=DNS:$name.test" > "$name.ext"
  openssl x509 -req -in "$name.csr" -CA ca.crt -CAkey ca.key -CAcreateserial \
    -days 1 -extfile "$name.ext" -outform DER -out "$name.der"
  mkdir "../$name"
  openssl pkcs8 -topk8 -nocrypt -in "$name.key" -outform DER -out "../$name/$name.key.der"
done
for name in edge control other; do
  cp ca.der edge.der control.der other.der "../$name/"
done
# The private CA never leaves this temporary issuer directory.
rm -- ca.key edge.key control.key other.key
