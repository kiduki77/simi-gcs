# Windows 설치기 (G8-04)

서명한 MSI 하나로 깨끗한 Windows 11 PC에 Simi GCS를 설치한다. 설치가 끝나면 `SimiGCS` 서비스가 가상 계정 `NT SERVICE\SimiGCS`로 돌고, 첫 실행 마법사가 관리자를 기다린다.

## 만드는 법

```
simi-installer fetch --cache <cache>
simi-installer build --profile release --version X.Y.Z --bins <bins> --web <web/apps/gcs/dist>
                     --cache <cache> --vc-redist <dir> --models <dir>
                     --sign <thumbprint> --timestamp <url> --out <out>
```

- `fetch`는 `payload.toml`의 url에서 archive를 `curl.exe`로 받고 sha256을 맞춰 본다. 같은 sha256의 archive가 이미 있으면 다시 받지 않는다.
- `build`는 인터넷 없이 돈다. cache의 archive, `--bins`의 `simi-gcs.exe`, `simi-gcs-shell.exe`, `simi-predictor.exe`, 빌드한 웹 앱만 읽는다.
- `--vc-redist`에는 VC++ 런타임과 OpenMP DLL을 한 폴더에 모아 준다. PE가 가져다 쓰는데 옆에 없는 DLL만 그 PE 옆에 복사한다.
- `release`는 `--models`, `--sign`, `--timestamp`가 모두 있어야 한다. `ci`는 모델 없이 만들고 시간 도장 없이 서명할 수 있다.
- 결과는 `<out>/simi-gcs-<판>-x64/`에 MSI, 바깥 cab, `release_manifest.json`으로 놓인다. cab 하나는 압축 전 1 GiB까지 담는다.
- 오류는 `error: <code> <params>` 한 줄이고 종료 코드는 1이다.

## 서명 순서

1. 우리 PE 셋만 서명한다. 남의 파일은 한 바이트도 바꾸지 않는다.
2. 서명한 바이트로 `release_manifest.json`을 다시 쓴다.
3. `wix build`로 MSI와 cab을 만든다.
4. cab을 서명한다.
5. `wix msi inscribe`가 cab마다 `MsiDigitalSignature` 줄과 인증서를 적는다. inscribe는 서명의 hash를 적지 않으므로 `cab-hashes.ps1`이 `MsiGetFileSignatureInformation`의 hash를 그 줄에 더한다.
6. MSI를 서명한다.

## 설치가 지키는 것

- Restart Manager를 끈다(`MSIRESTARTMANAGERCONTROL=Disable`). 설치는 어떤 프로그램도 닫지 않는다. 쓰는 중인 셸 파일은 다시 켤 때 바뀌고 `msiexec`는 3010을 낸다.
- 수리와 제거는 `InstallInitialize` 바로 뒤에 설치된 `simi-gcs.exe lock-check`를 돈다. GCS가 `var/gcs.lock`을 쥐고 있으면 3을 내고 MSI는 아무것도 바꾸기 전에 되돌린다. `simi-gcs.exe`가 없는 망가진 설치에서는 이 검사를 건너뛰어 수리와 제거가 된다.
- 설치 폴더는 `C:\Program Files\Simi GCS\`로 고정이다. 명령줄의 `INSTALLDIR`, `VARDIR`, `LOGSDIR`는 `SetDirectory`가 덮어써서 무시된다. 다른 곳에 깔리면 lock-check가 설치된 exe를 찾지 못하기 때문이다.
- 큰 판 올림은 옛 제품을 먼저 지운다(`afterInstallValidate`). 옛 패키지의 lock-check가 그 제거를 지킨다.
- 새로 설치할 때는 검사가 없다. 다른 프로세스가 잠금을 쥐고 있으면 서비스가 `RUNNING` 전에 끝나서 설치가 실패한다.
- `var/`와 `logs/`는 MSI가 상속 없는 ACL(SYSTEM, Administrators, 서비스 SID)로 만들고 그 안의 파일은 갖지 않는다. 그래서 제거해도 운영 자료가 남는다.
- 남는 틈. 셸이 검사와 `StopServices` 사이에 서비스를 켜는 몇 초, 서비스가 실패한 뒤 다시 켜지기까지의 5초, 보류된 복원이 `START_PENDING` 중에 잠금을 잠깐 놓는 때다. 비행 중에 관리자가 `sc stop`을 직접 치는 일은 설치기가 막지 않는다.

## 방화벽

Domain과 Private 프로필에만 들어오는 허용 규칙을 만든다. 묶음 이름은 `Simi GCS`다.

| 프로그램 | 규약 | 포트 | 원격 |
|---|---|---|---|
| `simi-gcs.exe` | TCP | 8000, 8010, 8443 | 모두 |
| `simi-gcs.exe` | UDP | 14600-14849 | 모두 |
| `simi-gcs.exe` | UDP | 14549 | 같은 망 |
| `mediamtx\mediamtx.exe` | TCP | 8554, 8889 | 모두 |
| `mediamtx\mediamtx.exe` | UDP | 8189 | 모두 |

## 도구와 라이선스

- WiX는 `dotnet-tools.json`에 5.0.2로 고정한다. 라이선스는 MS-RL이다. WiX 6과 7은 쓰려면 Open Source Maintenance Fee EULA에 동의해야 해서 고르지 않았다. 판을 올릴 때 그 동의를 사용자가 정한다.
- 방화벽 확장은 같은 판의 `WixToolset.Firewall.wixext`다. 서비스 실패 동작은 같은 판의 `WixToolset.Util.wixext`가 건다. Windows Installer의 `MsiServiceConfigFailureActions`는 서비스를 `SERVICE_START` 없이 열어서 다시 시작 동작을 걸면 오류 1939로 설치가 되돌아간다.
- `signtool.exe`는 `SIMI_SIGNTOOL`, 없으면 가장 새 Windows SDK의 x64 판을 쓴다. `wix`는 `SIMI_WIX`, 방화벽 확장은 `SIMI_WIX_FIREWALL`, util 확장은 `SIMI_WIX_UTIL`(경로나 `id/판`)로 바꿀 수 있다.
- 실은 archive의 라이선스는 `release_manifest.json`의 `licenses`와 설치 트리의 `licenses/`에 둔다. COLMAP archive에는 라이선스 파일이 없어서 `licenses/colmap.txt`를 함께 싣는다.
