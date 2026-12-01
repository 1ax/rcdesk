# Тестовый домен AD (слайс AD, D94)

Samba AD DC в Docker — замена настоящему Microsoft AD для разработки. Только для локальной машины:
пароли ниже известны всем, наружу порты не публиковать.

```sh
docker build -t rcdesk-samba-ad infra/ad-test
docker run -d --name rcdesk-ad --hostname dc1 --privileged \
  -p 127.0.0.1:1389:389 -p 127.0.0.1:1636:636 rcdesk-samba-ad
docker cp rcdesk-ad:/var/lib/samba/private/tls/ca2.pem /tmp/rcdesk-ad-ca.pem   # CA для LDAPS
```

| Что | Значение |
|---|---|
| LDAPS | `ldaps://127.0.0.1:1636` (сертификат DC с SAN `127.0.0.1` и `dc1.test.rcdesk.lan`) |
| База | `DC=test,DC=rcdesk,DC=lan` |
| Группа техподдержки | `CN=rcdesk-support,CN=Users,DC=test,DC=rcdesk,DC=lan` (в ней группа `helpdesk-l2`) |
| Служебная учётка | `svc-rcdesk@test.rcdesk.lan` / `Svc-R3ad!pass` |
| `support1` / `Supp0rt-1!pass` | в группе, включён, имя «Иван Петров» (кириллица в DN) |
| `support2` / `Supp0rt-2!pass` | в группе, **отключён** |
| `support3` / `Supp0rt-3!pass` | в группе через вложенную `helpdesk-l2` |
| `user1` / `Us3r-1!pass` | не в группе |
| Администратор | `Administrator` / `Adm1n-Pass!2026` (`docker exec rcdesk-ad samba-tool …`) |

Проверка: `LDAPTLS_CACERT=/tmp/rcdesk-ad-ca.pem ldapsearch -H ldaps://127.0.0.1:1636 -D svc-rcdesk@test.rcdesk.lan -w 'Svc-R3ad!pass' -b DC=test,DC=rcdesk,DC=lan '(sAMAccountName=support*)' memberOf userAccountControl`.

Отключить/включить пользователя для проверки отзыва: `docker exec rcdesk-ad samba-tool user disable support1` (`enable`).
