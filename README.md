# 스마트 물품실사 — Rust + Slint (2종 앱 + 모바일 웹)

학교 물품 실사를 위한 Windows 데스크톱 앱 2종과, 서버에 내장된 모바일 웹 클라이언트입니다.
전용 계획서 [`plan.md`](plan.md)(Rust + Slint 통합 개발 계획서)에 따라 구현했으며,
구 단일 HTML 앱(및 GitHub Pages 배포)은 제거되었습니다.

## 앱 구성

| 앱 | 실행 파일 | 역할 |
|---|---|---|
| **앱 1 — 대량 사진 AI 자동 매칭기** | `school-standalone.exe` | 엑셀 병합(`school_assets.db`) → 사진 폴더 또는 다중 사진 파일 일괄 투입 → EXIF 군집화·고해상도 ROI 크롭·회전·QR/PP-OCRv5 판독·AI 스티커/비-스티커 자동분류·DB 매칭(95%+ 자동 확정/검수 큐) → HWPX 불용결정조서·결과 엑셀 출력. 4탭 Slint UI (`StandardListView` + 읽기전용 포커스 필드로 NVDA·내레이터 스크린리더 완전 지원), 완전 오프라인 |
| **앱 2 — 서버 호스트** | `school-server.exe` | 서버단 전용 Slint 제어 UI(접속 QR 표시, DB·PIN·포트·Tailscale Serve/Funnel 제어, 시작/중지, 실시간 로그) + 내장 웹 서버. Tailscale 모드에서는 `127.0.0.1`에만 바인딩해 LAN 직접 접속을 차단하고 Tailscale HTTPS 웹앱으로만 접속을 받습니다 |
| **앱 2 — Tailscale 웹앱 클라이언트** | 서버가 서빙 (브라우저) | 홈의 3대 버튼: ①**사진 여러 장 일괄 업로드(AI 자동분류·매칭)** — 스티커 사진은 DB 자동 매칭, 비-스티커·저신뢰도 사진은 수동 검수 대기열로 분류 ②스티커 사진 1장 인식·업로드(파일 업로드 + 카메라 촬영) ③DB 물품 검색 및 상세 화면 최상단 사진 업로드. 서버 실행 파일에 내장되어 별도 배포 불필요 |
| **CLI** | `school-cli.exe` | GUI 없이 검증·운영: `init-db`/`stats`/`search`/`suggest`/`attach`/`scan`/`ocr`/`hwpx`/`export-xlsx`/`serve`/`status` |

공통 엔진은 `crates/school-core`(SQLite·엑셀·이미지·매칭·HWPX·엑셀 출력),
웹 서버/모바일 웹은 `crates/school-web`가 담당합니다. 세 앱 모두 동일한
**`school_assets.db`**(SQLite, WAL 모드)를 공유합니다.

## 빌드·실행

```powershell
cargo build --release          # 또는 디버그: cargo build
# 산출물: target\release\school-standalone.exe / school-server.exe / school-cli.exe

# 앱1 (엑셀 동기화 후 사진 일괄 매칭)
.\target\release\school-standalone.exe

# 앱2 서버 호스트 (Slint 제어 UI에서 시작 버튼)
.\target\release\school-server.exe
# 헤드리스 서버 (CLI, Tailscale Serve 모드 시 기본 127.0.0.1:8080 바인딩):
.\target\release\school-cli.exe serve --db school_assets.db --serve --pin 123456
```

요구 사항: Rust 1.82+ (MSVC 타깃, 단 `oar-ocr` 의존성 때문에 실제로는 1.95+).
첫 빌드는 crates.io에서 의존성을 받습니다(Slint 포함이라 수 분 걸립니다).
Windows Defender가 빌드 스크립트 실행을 일시 차단(os error 5)하면 같은 명령을
재시도하면 됩니다. OCR 모델은 빌드와 별도로 `scripts/download_models.ps1`로
받아 exe 옆 `models/`에 배치하세요.

## 핵심 동작

- **엑셀 병합**: `물품보유현황.xlsx`(2,364건)를 `school_assets.db`에 upsert합니다.
  물품관리번호 열이 없는 원본 형식은 구 앱 규칙대로 합성 키
  `{목록번호}-{취득일YYYYMMDD}-{순번}`를 만듭니다. 재동기화해도 실사 상태와
  사진 BLOB은 보존됩니다.
- **사진 표준화**: 긴 변 1,280px JPEG(품질 80) + 썸네일, EXIF 방향 보정.
- **일괄 매칭 파이프라인**: EXIF 촬영시각 12초 군집화 → 다중 스티커 경계 분할 →
  고해상도 원본 디코딩 + 다중 임계값 밝은 스티커 ROI 크롭·회전(0°/90°/270°/180°) +
  QR(rqrr)·PP-OCRv5 ONNX 3단계 조기종료 판독 → 내장 AI 스티커/비-스티커 자동 분류 →
  구조화 RFID 파서(8-8 분류번호·취득일·교실 호수·취득단가·모델명) + 유일성 마진 가드(`>= 0.95` 자동 확정,
  비-스티커·저신뢰도는 수동 검수 큐) → 동반 외형·파손 사진 자동 귀속(중복 방지).
- **웹앱 다중 사진 AI 일괄 업로드 (`POST /api/batch/analyze`)**: Standalone과 동일하게 웹에서도 사진 여러 장을 한꺼번에 선택·드래그앤드롭하여 올리면 서버 내장 AI가 스티커 사진은 DB에 자동 매칭·첨부하고, 스티커가 없거나 모호한 사진은 썸네일·고해상도 확대 미리보기·AI 판독 내용·추천 후보(불용가능/불용불가·타교사 작업 배지 포함)·최근 연결 빠른 칩·직접 DB 검색(유의어 포함)이 포함된 수동 검수 대기열로 자동 분리합니다.
- **교사명 로그인 & 관리자(`admin`) 웹 HWPX 출력**: PIN 미설정 서버에서는 **교사명만 입력**해 바로 로그인(PIN 설정 시 교사명+PIN, 서버측 ASCII hex HttpOnly 세션)하고, 상단 헤더에서 언제든 교사 전환과 사진 업로드에 접근할 수 있습니다. 모든 상태 수정·사진 첨부·일괄 자동매칭에 작업 교사명이 기록되며, 검색 필터(`내 작업만` / `아직 아무도 작업 안 함` / 교사별 선택)·홈 교사별 현황·상세 화면 타교사 작업 경고 배너·동시 수정 `409 Conflict` 보호·일괄 업로드 타교사 작업 물품 자동매칭 차단(수동검수 회송)으로 여러 교사가 중복 작업하는 것을 방지합니다. **관리자 계정(`admin` / 기본 비밀번호 `123admin`, 환경변수 `SCHOOL_ADMIN_PASSWORD`로 변경 가능)**으로 로그인하면 웹에서 직접 학교명·제목·부서·사용용도를 편집해 **HWPX 불용결정조서(.hwpx / 100건 초과 시 .zip) 및 결과 엑셀(.xlsx)을 다운로드**하고 일괄 불용대상 전환을 수행할 수 있습니다.
- **검색**: 품명·번호 부분검색 + **초성 검색**(품명·장소 대상, 공백 무시, 예: `ㅇㅊㄱ` → 예취기) +
  **내장 한국어 유의어 사전**(예: `책상` ↔ `탁자`) 및 선택적 ONNX 의미 임베딩(`-WithEmbed`).
  정확히 맞는 결과가 있을 때도 의미 유사 물품을 하단에 함께 보여주고,
  모바일 웹 검색창에서는 타이핑 중 **연관 품명 자동추천**(`/api/suggest`)이 드롭다운으로 뜹니다.
- **보유기간(내용연수) 기반 불용 가능 자동 판별**: `물품보유현황.xlsx`의 `취득일` + `내용연수`를 오늘 날짜와 비교해 **`불용가능(내용연수 경과)` / `불용불가(잔여 기간)` / `연수미지정`**을 자동 계산합니다. 단독 앱·Tailscale 웹앱·CLI·결과 엑셀 모두에서 **품명 바로 옆과 상세 화면 최상단 배너**에 가장 잘 보이도록 노출되며, `불용가능만` 필터 조회도 지원합니다.
- **HWPX 불용결정조서**: `assets/불용결정조서(직업부).hwpx.hwpx` 양식(kordoc 파싱으로
  확인한 15열·장부가액 2단 헤더)의 헤더·제목·표 틀을 그대로 보존하고 데이터 행만
  Rust가 조립합니다. **학교명/기관명(양식 내 `미추홀학교` 등 자동 치환 + 보관기관명 열 반영)·문서 제목·부서·사용용도·금액단위·회계구분·처분의견·단위**를 모두 편집할 수 있으며 편집 값은 DB 메타에 자동 저장됩니다. 100건 단위 파일 분할.

## 파일 구성

| 경로 | 설명 |
|---|---|
| `plan.md` | Rust + Slint 통합 개발 계획서 (원본 계획) |
| `PROGRESS.md` | 인수인계 문서 — 설계 결정, 검증 결과, 미검증 사항 (필독) |
| `Cargo.toml` 워크스페이스 | `crates/school-core`, `crates/school-web`, `apps/{standalone,server,cli}` |
| `물품보유현황(261211).xlsx` | 빌드 입력 원본 엑셀 (앱1에서 DB로 동기화) |
| `scripts/download_models.ps1` | PP-OCRv5 모바일 ONNX 모델 다운로드(SHA-256 검증) |
| `models/` | 다운로드된 OCR 모델 3종 (gitignore, exe 옆에 배치) |
| `assets/` | HWPX 불용결정조서 양식 (`불용결정조서(직업부).hwpx.hwpx`) |
| `docs/hwpx-reference/` | HWPX 구조 참고자료 (구 빌드에서 이관) |

## ⚠️ 운영·보안 주의

- **GitHub Pages는 제거되었습니다.** 더 이상 공개 웹 배포는 없습니다.
  단, 저장소 루트의 `물품보유현황(261211).xlsx` 자체는 여전히 저장소에 포함되어
  있으므로, 저장소가 공개 상태라면 내부 자료 공개 여부를 재확인하세요.
- `school_assets.db`와 사진 백업 파일은 `.gitignore`에 등록되어 커밋되지 않습니다.
- 앱2 서버는 **Tailscale Serve HTTPS 주소**(`https://PC이름.테일넷.ts.net`) 경유 접속을
  전제로 합니다(스마트폰 카메라 권한에는 HTTPS 필요). PIN을 설정하면 모바일/API
  접속에 PIN이 필요합니다. 앱1과 앱2 서버가 같은 DB를 동시에 쓰는 경우 WAL+busy_timeout
  으로 완화되지만, 동시 쓰기는 운영 순서를 구분하는 것이 안전합니다.

## AI/OCR — PP-OCRv5 모바일 ONNX (연결 완료)

CPU 전용 경량 OCR **PP-OCRv5 모바일**(텍스트 탐지 det 약 4.6MB + 한국어 인식
rec 약 12.8MB + 사전, 합계 약 18MB)을 `oar-ocr`(ONNX Runtime) 엔진으로
실행합니다. 스티커의 한글 품명과 관리번호 숫자를 함께 읽어 DB와 대조합니다.

모델은 저장소에 포함하지 않으므로 최초 1회 다운로드가 필요합니다(SHA-256 검증):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1
# 고정밀 서버 텍스트 검출 모델(pp-ocrv5_server_det.onnx, ~84MB)까지 함께 받으려면:
powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1 -HighAccuracy
# 배포 시: exe 옆 models\ 폴더에 넣어주세요 (-OutDir <exe폴더>\models)
```

- 모델 탐색 순서: `SCHOOL_MODELS_DIR` 환경변수 > exe 옆 `models/` >
  현재 디렉터리 `models/`. `pp-ocrv5_server_det.onnx`가 있으면 자동으로 고정밀 검출 모델을 우선 사용합니다. QR이 읽히면 우선 사용하고, 아니면 표·기울기·CLAHE·이중뷰 신뢰도 융합 OCR로 폴백합니다.
- 모델이 없으면 QR 판독만 동작하고 나머지는 검수 큐로 분류됩니다(앱이 죽지 않음).
- 앱1(standalone)·앱2(server) 모두 `school-core`의 `default_engine()`를 공유하므로
  한 번의 연결로 양쪽에서 동작합니다. ONNX Runtime은 exe에 정적 링크되어
  별도 DLL이 필요 없습니다(배포물 = exe + `models/` 3개 파일).
- 판독만 따로 확인할 때는 `school-cli ocr --image <사진>`을 쓰세요.
- 스티커/비-스티커 판별은 별도 외부 객체 탐지 모델(YOLOE) 없이 내장 **밝은 직사각형 ROI 탐지 + QR + PP-OCRv5 + 구조화 RFID 필드 파싱(`classify_photo_by_ai`)**으로 자동 수행합니다(자세한 내용은 `PROGRESS.md` §3·§5 참고).
