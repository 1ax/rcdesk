#!/bin/sh
# Тестовый домен TEST.RCDESK.LAN для слайса AD (D94). Только для разработки: пароли известны.
set -e
TLS=/var/lib/samba/private/tls
if [ ! -f /var/lib/samba/private/sam.ldb ]; then
  rm -f /etc/samba/smb.conf
  samba-tool domain provision --realm=TEST.RCDESK.LAN --domain=TESTRC --server-role=dc \
    --dns-backend=SAMBA_INTERNAL --adminpass='Adm1n-Pass!2026' --use-rfc2307
  samba-tool group add rcdesk-support
  samba-tool group add helpdesk-l2
  samba-tool group addmembers rcdesk-support helpdesk-l2
  samba-tool user create support1 'Supp0rt-1!pass' --given-name=Иван --surname=Петров
  samba-tool user create support2 'Supp0rt-2!pass'
  samba-tool user create support3 'Supp0rt-3!pass'
  samba-tool user create user1 'Us3r-1!pass'
  samba-tool user create svc-rcdesk 'Svc-R3ad!pass'
  samba-tool group addmembers rcdesk-support support1,support2
  samba-tool group addmembers helpdesk-l2 support3
  samba-tool user disable support2
  # Свой CA и сертификат DC с SAN на имя и 127.0.0.1 (как выдал бы AD CS).
  mkdir -p "$TLS" && cd "$TLS"
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
    -subj "/CN=rcdesk test CA" -keyout ca2.key -out ca2.pem 2>/dev/null
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -subj "/CN=dc1.test.rcdesk.lan" -keyout dc.key -out dc.csr 2>/dev/null
  printf "subjectAltName=DNS:dc1.test.rcdesk.lan,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n" > ext
  openssl x509 -req -in dc.csr -CA ca2.pem -CAkey ca2.key -CAcreateserial -days 3650 \
    -extfile ext -out dc.pem 2>/dev/null
  chmod 600 dc.key ca2.key
  sed -i "/\[global\]/a\\\ttls keyfile = $TLS/dc.key\n\ttls certfile = $TLS/dc.pem\n\ttls cafile = $TLS/ca2.pem" \
    /etc/samba/smb.conf
fi
exec samba -i --debug-stdout
