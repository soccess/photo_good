# 스마트 물품실사 — Rust + Slint (`school-server` + 내장 웹앱)

학교 물품 실사를 위한 Windows 서버 호스트 데스크톱 앱(`school-server.exe`)과 내장 모바일/반응형 웹 클라이언트입니다.
(`school-standalone`과 `school-cli`는 제거되었으며, `school-server`에서 엑셀→DB 동기화와 Tailscale Funnel/Serve HTTPS · 로컬/LAN 웹 서버 제어를 통합 제공합니다.)

## 앱 구성

| 구성 | 실행 파일 / 위치 | 역할 |
|---|---|---|
| **서버 호스트** | `school-server.exe` | Slint 제어 UI(엑셀 `.xlsx/.xls` → SQLite `school_assets.db` 생성·병합 동기화, DB·PIN·포트 설정, Tailscale Funnel/Serve 터널 제어·상태 점검, OCR 모드·모델 다운로드, HTTPS/로컬 접속 QR 표시, 실시간 현황·로그) + 내장 웹 서버 (Tailscale 모드 `127.0.0.1:포트` / 로컬 모드 `0.0.0.0:포트`) |
| **웹앱 클라이언트** | 서버가 서빙 (브라우저) | 홈의 4대 버튼: ①**사진 여러 장 일괄 업로드(AI 자동분류·매칭)** — 스티커 사진은 DB 자동 매칭, 비-스티커·저신뢰도·타교사 작업 사진은 수동 검수 대기열로 분류 ②스티커 사진 1장 인식·업로드 ③DB 물품 검색 · 사진 첨부 · HWPX 일괄선택 담기 ④**교사 전원 HWPX 불용결정조서·결과 엑셀 통합 출력** (본인 + 다른 교사 작업 물품 체크박스 선택). 서버 실행 파일에 내장되어 별도 배포 불필요 |

공통 엔진은 `crates/school-core`(SQLite·엑셀·이미지·매칭·HWPX·엑셀 출력),
웹 서버/모바일 웹은 `crates/school-web`가 담당합니다.

## 빌드·실행

```powershell
cargo build --release          # 또는 디버그: cargo build
# 산출물: target\release\school-server.exe

# 서버 호스트 실행 (Slint UI에서 엑셀 → DB 동기화 후 서버 시작)
.\target\release\school-server.exe
```

요구 사항: Rust 1.82+ (MSVC 타깃, 단 `oar-ocr` 의존성 때문에 실제로는 1.95+).
첫 빌드는 crates.io에서 의존성을 받습니다(Slint 포함이라 수 분 걸립니다).
Windows Defender가 빌드 스크립트 실행을 일시 차단(os error 5)하면 같은 명령을
재시도하면 됩니다. OCR 모델은 빌드와 별도로 `scripts/download_models.ps1`로
받아 exe 옆 `models/`에 배치하세요(또는 서버 UI의 `필수 받기` / `고정밀 받기` 버튼 사용).

## 핵심 동작

- **엑셀 → DB 병합 동기화**: 서버 UI의 `엑셀 파일`에서 `물품보유현황.xlsx`(또는 `.xls`)를 선택하고 `DB 동기화`를 누르면 `school_assets.db`를 자동 생성하거나 기존 DB에 upsert합니다.
  물품관리번호 열이 없는 원본 형식은 합성 키 `{목록번호}-{취득일YYYYMMDD}-{순번}`을 만듭니다. 재동기화해도 실사 상태와 사진 BLOB은 보존됩니다.
- **사진 표준화**: 긴 변 1,280px JPEG(품질 80) + 썸네일, EXIF 방향 보정.
- **웹앱 다중 사진 AI 일괄 업로드 (`POST /api/batch/analyze`)**: 사진 여러 장을 한꺼번에 선택·드래그앤드롭하여 올리면 서버 내장 AI가 스티커 사진은 DB에 자동 매칭·첨부하고, 스티커가 없거나 모호한 사진·타교사 작업 물품은 수동 검수 대기열로 자동 분리합니다.
- **교사명 로그인 & 교사 전원 HWPX 통합 출력**: PIN 미설정 서버에서는 **교사명만 입력**해 바로 로그인(PIN 설정 시 교사명+PIN, 서버측 ASCII hex HttpOnly 세션)하고, 누가 작업·다운로드했는지 로그와 DB에 기록합니다. **교사명으로 로그인한 누구나** 본인 및 다른 교사의 작업 물품을 교사별/개별 체크박스로 선택(또는 검색 화면 일괄선택 담기)해 **HWPX 불용결정조서(.hwpx / 100건 초과 시 .zip) 및 결과 엑셀(.xlsx)을 다운로드**할 수 있으며, `admin` 계정(기본 비밀번호 `123admin`, 환경변수 `SCHOOL_ADMIN_PASSWORD`)은 일괄 불용대상 전환 등 DB 관리 기능을 추가로 제공합니다.
- **검색**: 품명·번호 부분검색 + **초성 검색**(품명·장소 대상, 공백 무시, 예: `ㅇㅊㄱ` → 예취기) + **내장 한국어 유의어 사전** 및 선택적 ONNX 의미 임베딩(`-WithEmbed`).
- **보유기간(내용연수) 기반 불용 가능 자동 판별**: `취득일` + `내용연수`를 오늘 날짜와 비교해 **`불용가능(내용연수 경과)` / `불용불가(잔여 기간)` / `연수미지정`**을 자동 계산합니다.
- **HWPX 불용결정조서**: `assets/불용결정조서(직업부).hwpx.hwpx` 양식의 헤더·제목·표 틀을 그대로 보존하고 데이터 행만 조립합니다(100건 단위 파일 분할).

## 파일 구성

| 경로 | 설명 |
|---|---|
| `plan.md` | Rust + Slint 통합 개발 계획서 (초기 원본 계획) |
| `PROGRESS.md` | 인수인계 문서 — 설계 결정, 검증 결과, 변경 이력 |
| `Cargo.toml` 워크스페이스 | `crates/school-core`, `crates/school-web`, `apps/server` |
| `scripts/download_models.ps1` | OCR ONNX 모델 다운로드(SHA-256 검증) |
| `models/` | 다운로드된 OCR 모델 (gitignore, exe 옆에 배치) |
| `assets/` | HWPX 불용결정조서 양식 (`불용결정조서(직업부).hwpx.hwpx`) |
| `docs/hwpx-reference/` | HWPX 구조 참고자료 |

## ⚠️ 운영·보안 주의

- 학교 내부 물품대장 원본 엑셀(`물품보유현황*.xlsx`)은 로컬 입력 파일로만 보관하며 Git에 포함하지 않습니다(`.gitignore`).
- `school_assets.db`와 사진 백업 파일은 `.gitignore`에 등록되어 커밋되지 않습니다.
- `school-server`의 **Tailscale Funnel**(외부 인터넷 공개 HTTPS, `*.ts.net`) / **Tailscale Serve**(Tailnet 내부 HTTPS) 모드에서는 `127.0.0.1:포트`에만 바인딩하여 LAN 직접 접속을 차단하고, 중지·창 종료 시 터널을 자동 해제합니다. Funnel 모드에서 PIN이 비어 있으면 6자리 PIN을 자동 생성합니다.
- **로컬/LAN 전용** 모드에서는 평문 HTTP(`0.0.0.0:포트`)로 동작하므로 같은 네트워크 기기가 모두 접근할 수 있어 필요 시 PIN을 설정하세요. (HTTPS가 없는 평문 HTTP 환경에서는 모바일 브라우저의 실시간 카메라 접근(`getUserMedia`)이 제한될 수 있으나, Tailscale HTTPS 주소 또는 `<input capture="environment">` 촬영·파일 업로드로 사용할 수 있습니다.)

## AI/OCR — PP-OCRv6/v5 ONNX

```powershell
powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1
# 고정밀 텍스트 검출 모델(pp-ocrv6_medium_det.onnx)까지 함께 받으려면:
powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1 -HighAccuracy
```

- 모델 탐색 순서: `SCHOOL_MODELS_DIR` 환경변수 > exe 옆 `models/` > 현재 디렉터리 `models/`.
- 모델이 없으면 QR 판독만 동작하고 나머지는 검수 큐로 분류됩니다.
