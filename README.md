# raitaru-agent

[Raitaru](https://raitaru.com)는 서버와 GPU 상태를 웹에서 한눈에 보는 모니터링 서비스입니다.

이 저장소는 모니터링할 서버에 설치하는 Agent의 소스입니다.

Agent가 서버 상태를 주기적으로 읽어 보내면, 웹 대시보드에서 그래프와 알림으로 볼 수 있습니다.

서버와 대시보드 코드는 이 저장소에 없습니다.

## 수집하는 정보

- CPU 사용률, 온도
- 메모리, 스왑 사용량
- load average, 가동 시간
- GPU 사용률, VRAM, 온도, 전력
- 디스크 읽기·쓰기 속도, 마운트별 용량
- 네트워크 송수신 속도
- 처음 등록할 때 호스트 이름, OS 이름, CPU 아키텍처

파일 내용, 프로세스 목록, 로그, 계정 정보, IP 주소는 수집하지 않습니다.

보내는 데이터의 정확한 형식은 [`crates/protocol`](crates/protocol/src/telemetry.rs)에 있습니다.

## 설치

설치 명령은 웹 대시보드의 "서버 추가"에서 받을 수 있습니다.

설치 스크립트는 이 저장소의 [최신 릴리스](https://github.com/BBIP/raitaru-agent/releases/latest)에서 Agent 바이너리를 받습니다. 릴리스마다 같은 태그의 소스가 이 저장소에 있습니다.

받은 파일은 설치 스크립트가 자동으로 확인합니다. 직접 확인하려면 릴리스의 `SHA256SUMS`와 `SHA256SUMS.minisig`를 받아 아래처럼 실행합니다. 공개 키는 [`scripts/install.sh`](scripts/install.sh)의 `MINISIGN_PUBKEY`와 같습니다.

```sh
minisign -V -P RWQYrX4mfLqjhW9Yh2psIdn82HhXvn9Uce9tIJztzj2Vk01GKFNcAsg9 -m SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
```

## 업데이트

Agent는 스스로 업데이트하지 않습니다. 새 버전이 나오면 서버에서 아래 명령을 실행합니다.

```sh
curl -fsSL https://github.com/BBIP/raitaru-agent/releases/latest/download/install.sh | sudo sh
```

등록 토큰 없이 실행하면 기존 설정과 등록 정보를 그대로 두고 바이너리만 바꾼 뒤 서비스를 다시 시작합니다. 다시 등록할 필요가 없고 이력도 이어집니다.

웹에서 받은 설치 명령(`--token` 포함)을 다시 실행하면 "이미 등록된 서버"라며 멈춥니다.

## 제거

서버에서 아래 명령을 실행합니다. 서비스, 바이너리, 전용 사용자, 설정과 등록 정보(`/etc/raitaru-agent`)를 지웁니다.

```sh
curl -fsSL https://github.com/BBIP/raitaru-agent/releases/latest/download/uninstall.sh | sudo sh
```

설정을 남기려면 `sudo sh -s -- --keep-config`로 실행합니다.

서버 쪽 등록과 지표 이력은 웹 대시보드의 설정에서 서버를 삭제해야 지워집니다.

## 라이선스

[Apache-2.0](LICENSE)
