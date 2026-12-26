# Simi 판 사이 업그레이드기 (G8-06)

`simi-upgrader`는 GCS PC에 설치된 Simi GCS를 판 N에서 N+1로 올린다. N+1이 제대로 뜨지 않으면 N과 업그레이드 전 데이터로 되돌린다. 시동이 걸렸거나 시동 상태를 모르는 기체가 있으면 서비스를 멈추지 않는다(부록 B `Upgrade`).

## 쓰는 법

```
simi-upgrader upgrade --release <simi-gcs-N+1-x64 폴더> [--previous <simi-gcs-N-x64 폴더>]
simi-upgrader resume
```

- 관리자 권한으로 돌린다. 설치 폴더는 `SimiGCS` 서비스의 실행 파일 폴더이고 `C:\Program Files\Simi GCS`여야 한다.
- `--previous`는 지금 설치된 판의 release 폴더다. 그 manifest가 설치된 `release_manifest.json`과 바이트까지 같아야 한다. 업그레이드가 끝나면 설치된 판의 사본을 `var\upgrade\releases\`에 남기므로 다음 업그레이드부터는 필요 없다. MSI로 처음 설치한 뒤 첫 업그레이드에만 준다.
- 결과는 화면에 한국어 한 줄과 JSON 한 줄로 나오고 `var\upgrade\last.json`에 남는다.
- 종료 코드는 0 올림(`upgraded`), 2 사용법 오류, 3 거부나 원래대로 되돌림(`refused`, `aborted`, 판이 바뀌지 않음), 4 N으로 되돌림(`rolled_back`), 5 멈춤(`stuck`)이다.

## 순서

1. `var\upgrade\`를 SYSTEM과 Administrators만 쓸 수 있게 만든다. 이미 있으면 소유자와 DACL을 SDDL로 읽어 본다. 서비스 계정이 먼저 만들었거나 권한이 넓으면 거부한다.
2. `upgrader.lock`을 잡는다. 끝나지 않은 `journal.json`이 있으면 `resume`만 받는다.
3. 서비스가 시작이나 정지 중이면 끝날 때까지 기다린다. `STOPPED`는 종료 코드가 `NO_ERROR`일 때만 멈춘 것으로 본다. 다른 코드면 SCM이 5초 뒤 다시 켜므로 거부한다.
4. 서비스가 돌면 `GET /api/platform/v1/upgrade-check`를 묻는다. `clear`만 통과한다. 링크가 아직 자리 잡는 중이면 120초까지 다시 묻는다.
5. 디스크 공간을 보고, 두 release 폴더를 `var\upgrade\releases\<판>\`에 복사한다. 그 복사본의 MSI를 `msiexec /a`로 풀어 파일마다 manifest의 크기와 sha256을 맞춰 본다. 이 뒤로 USB의 폴더는 읽지 않는다.
6. 서비스 시작 유형을 `disabled`로 바꾸고 상태를 다시 읽는다. 셸이 그 사이에 서비스를 켰으면 돌고 있는 경우로 다룬다.
7. STOP 바로 앞에서 다시 묻는다. `clear`일 때만 STOP을 보낸다.
8. `var\gcs.lock`이 풀리고 보류된 복원이 없으면 `simi-store`로 `VACUUM INTO` 사본을 뜨고 비밀값과 설정을 바이트 그대로 복사한다.
9. `msiexec /i`로 N+1을 큰 판 올림으로 설치한다. MSI가 서비스를 켠다. N+1은 시작할 때 마이그레이션을 하고 그 뒤에 HTTP를 연다.
10. 같은 PID의 N+1이 `/health/live`에 답하고 설치 트리가 N+1 manifest와 같으면 올림이 끝난다.

## 되돌림

- N+1이 답하기 전에 멈추거나 PID가 바뀌면 시작 유형을 먼저 `disabled`로 바꿔 SCM의 재시작을 막는다.
- 답하는 N+1은 업그레이드 확인이 `clear`일 때만 STOP한다. `blocked`면 아무것도 멈추지 않고 `stuck`으로 끝난다.
- 답하지 않는 N+1은 멈추지 않는다. 스스로 끝나기를 10분 기다리고, 그래도 돌면 `stuck {step: stop, reason: never_answered}`로 끝난다.
- N+1이 멈추면 `msiexec /x`로 지우고, N+1이 쓴 `gcs.db`, `-wal`, `-shm`과 비밀값, 설정을 `var\upgrade\<id>\failed\`로 옮긴다. 사본을 `var\gcs.lock`을 쥔 채 되돌린다.
- N의 트리가 그대로면 시작 유형을 `auto`로 돌리고 켠다. 아니면 보관한 N의 MSI로 다시 설치한다. N이 답하고 트리가 N과 같으면 `rolled_back`이다.

## 멈춤과 resume

- 재부팅이나 중단으로 업그레이드가 끝나지 않으면 `simi-upgrader resume`을 돌린다. `journal.json`의 단계에서 이어간다. N+1 설치 전에 끊겼으면 원래대로 되돌린다(`aborted`). 설치 뒤면 N+1을 다시 확인하고, 아니면 되돌림을 마저 한다.
- `stuck`은 journal, 사본, `failed\`, 두 release 사본, `msiexec` 기록을 모두 남긴다. 그동안 서비스는 `disabled`라 켜지지 않는다. 원인을 없앤 뒤(착륙, 멈추지 않는 N+1 종료) `resume`을 돌린다.
- `journal.json`을 읽을 수 없으면 아무것도 바꾸지 않고 5로 끝난다.

## 남기는 것

- `var\upgrade\releases\`에는 끝난 뒤 설치된 판의 사본 하나만 남는다(판 하나 크기의 디스크).
- 업그레이드마다 `var\upgrade\<id>\`에 사본과 `install.log`, `uninstall.log`, `rollback.log`가 남는다. 다음 업그레이드가 자기 사본을 다 뜬 뒤에 지운다.

## 남는 틈

- 두 번째 확인과 STOP 사이의 밀리초 동안 기체가 시동을 걸 수 있다. 부록 B의 다른 자리와 같다.
- 3010이나 1641이면 셸(`simi-gcs-shell.exe`)만 다시 켤 때 바뀌어도 된다. 그 파일이 N의 바이트일 때만 받아 준다.
- 시험용 실패 주입은 `simi-gcs`의 기능 `upgrade-probe`다. `upgrader.yml`만 켜서 빌드한다. 납품 빌드는 기본 기능만 쓴다.
