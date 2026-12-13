# 진행상황 (PROGRESS) — Rust + Slint 물품실사 시스템

> 인수인계 문서. 계획서는 [`plan.md`](plan.md) (UTF-8 변환 완료, 구 CP949 원본 대체).
> 구 단일 HTML 앱은 이 리팩토링으로 **전면 제거**되었다 (아래 §1).

## 1. 현재 상태 요약

| 항목 | 상태 |
|---|---|
| 워크스페이스 빌드 | ✅ `cargo build --release --workspace` 성공 (`school-standalone`, `school-server`, `school-cli`) |
| 공통 코어 (`school-core`) | ✅ SQLite 스키마·upsert·검색(초성·유의어·선택적 ONNX 임베딩)·이미지 처리·QR/OCR·HWPX 생성·결과 엑셀 |
| 앱 1 단독 매칭기 (Slint 4탭) | ✅ 빌드 성공. `StandardListView` + 읽기전용 포커스 필드(NVDA·내레이터 스크린리더 접근성), 실제장소·불용사유 편집, 2탭 폴더/다중 파일 직접 선택 AI 일괄 분석, 검수 사진 미리보기, 비동기 엑셀/HWPX 출력 반영 |
| 앱 2 서버 호스트 (Slint) | ✅ 빌드 성공. Tailscale 모드 `127.0.0.1` 전용 바인딩, `LocalOnly` LAN QR 분기, 비동기 터널 제어, `StandardListView` 로그 접근성 반영 |
| 앱 2 Tailscale 웹앱 클라이언트 | ✅ **교사명만 입력 로그인 + 관리자(`admin`/`123admin`) 로그인**, 상단 헤더 상시 **사진 업로드**·**계정 변경** 버튼, **`POST /api/batch/analyze` 다중 사진 일괄 업로드 + 내장 AI 스티커/비-스티커 자동분류 + 타교사 중복작업 보호**, **웹 HWPX 불용결정조서·엑셀(.xlsx) 생성·다운로드**, 교사별 필터·타교사 경고·`409 Conflict` 방지 |
| 데스크톱 클라이언트 (`apps/client`) | 🗑️ **제거 완료** — Tailscale 웹앱 + 서버단 제어 구조로 일원화 |
| CLI (`school-cli`) | ✅ 전 명령(`init-db`/`stats`/`search`/`suggest`/`attach`/`scan`/`ocr`/`hwpx`/`export-xlsx`/`serve`/`status`) 반영 |
| GitHub Pages | 🗑️ **제거 완료** — `.github/workflows/pages.yml`, `index.html`, 구 HTML 산출물, `build/`(JS), `배포안내.md` 삭제. GitHub 저장소 설정에서 Pages가 아직 켜져 있으면 Settings → Pages에서 비활성화 필요 (저장소 파일로는 끌 수 없음) |
| PP-OCRv5 ONNX + 표·기울기·CLAHE·광학혼동 고도화 | ✅ **연결·고도화 완료** — `oar-ocr` 표/소형라벨 검출 최적화(`limit_side_len=1600`, `unclip_ratio=1.55`, `box_threshold=0.45`, `PerspectiveCubic`, `deskew_threshold=1.5°`, `split_column_gutters`/`split_line_gaps`), 적응형 CLAHE+언샤프 마스킹, 블루 RFID 워터마크 제거, 원색/보정 이중 뷰 CTC 신뢰도 융합, OCR 광학 혼동 가중 편집거리(`6↔8`, `0↔O↔Q`, `4↔6` 등), 선택형 `pp-ocrv5_server_det.onnx` 자동 우선 로드(`-HighAccuracy`). 실제 사진 5장(`assets/example_photo/` + `ex2/`) 검증 완료(유일 대장 물품 **4/4 100% 자동 매칭**, 대장 미등재 호수 1장 동일 품목 5건 96% 정확 추천) |

테스트: `cargo test --release --workspace` — `school-core` 단위 33개 + 통합(`e2e`, 실제 사진 5장 포함) 4개 + `school-web` 단위/HTTP 7개 = **총 44개 전부 통과**.

## 2. 코드 지도

```
Cargo.toml                  워크스페이스 (members 아래)
crates/school-core/         공통 엔진 (앱1·앱2·CLI 공유)
  src/db.rs                 스키마 + 구 DB 마이그레이션(컬럼 추가), upsert(사진·실사필드 보존), 검색·연관 품명 추천(캐시 인덱스), 사진 BLOB, sync_logs
  src/xlsx.rs               물품보유현황 파싱 (구 build.mjs 규칙 이관: 헤더 탐색·합계 중단·합성키·기관명 탐지)
  src/image_proc.rs         EXIF 방향/시각, 1280px JPEG80 + 썸네일, rqrr QR 판독
  src/match_engine.rs       초성 검색(품명·장소), Levenshtein 유사도, ID 토큰 추출, 후보 점수
  src/batch.rs              일괄 파이프라인: EXIF 12초 군집 → 파일명 판별 → QR/OCR → 자동확정(≥0.98)/검수큐 → 동반 귀속
  src/hwpx.rs               HWPX 불용결정조서 조립 (양식 헤더·표 틀 verbatim 보존, 데이터 행만 생성), 100건 분할
  src/semantic.rs           내장 한국어 유의어 사전 + 선택적 CPU ONNX 임베딩(multilingual-e5-small INT8)
  src/model.rs              도메인 모델, 상태/사진 역할 검증(`is_valid_status`, `is_valid_role`)
  src/error.rs              공통 에러 타입
  src/export.rs             결과 .xlsx (rust_xlsxwriter)
  tests/e2e.rs              실제 엑셀 2364건 동기화·예취기 3건·HWPX 구조·엑셀 출력 통합 검증
crates/school-web/          앱2 서버 공용 (Slint 호스트 + CLI serve 공유 라우터)
  src/lib.rs                axum REST API + HttpOnly 쿠키/X-Pin 인증 + ConnectInfo 레이트리밋 + spawn_blocking DB 처리
  src/netinfo.rs            Tailscale IP/DNS·LAN IP 탐지 및 Serve/Funnel/LocalOnly URL 분기
  assets/web.html           Tailscale 웹앱 클라이언트 (2대 버튼, <canvas> 리사이즈, 후보 확정+불용사유, 검색·첨부)
apps/standalone/            앱1 Slint (`StandardListView` 스크린리더 접근성, ui/standalone.slint 4탭 + main.rs)
apps/server/                앱2 호스트 Slint (Tailscale 전용 127.0.0.1 바인딩·QR·제어·로그, ui/server.slint)
apps/cli/                   헤드리스 CLI (init-db/stats/search/suggest/attach/scan/ocr/hwpx/export-xlsx/serve/status)
assets/                     HWPX 양식 뼈대 + 참고 PDF (구 앱과 동일)
docs/hwpx-reference/        HWPX 구조 참고자료 (구 build/refs에서 이관)
물품보유현황(261211).xlsx   입력 원본 엑셀
school_assets.db            실행 시 생성 (커밋 금지, .gitignore)
```

## 3. 설계 결정 (중요)

1. **DB는 `school_assets.db` 단일 파일, WAL 모드.** 앱1·앱2·CLI가 공유한다.
   스키마는 plan.md §2.1을 따르되 구 앱 보조 컬럼(`qty, unit_price, orig_status,
   life_years`)과 사진 역할 구명칭(전체외형→물품전체 등) 호환을 유지한다.
   구 HTML 앱 백업 `.db`를 열면 없는 컬럼만 ALTER로 추가하는 마이그레이션이 돈다
   (`photo_type` → `photo_role` 복사 포함) — 기존 백업을 그대로 이어 쓸 수 있다.
2. **엑셀 동기화는 upsert.** `asset_manage_no` 충돌 시 대장 필드만 갱신하고
   `status/actual_location/remark`와 `asset_photos`는 건드리지 않는다 (plan §2.2).
3. **합성 관리번호 유지.** 원본 엑셀에 취득번호 열이 없어
   `{물품목록번호}-{취득일YYYYMMDD}-{순번}` 규칙을 그대로 쓴다 (구 build.mjs와 동일).
   실제 값 형태: `21101701-22407315-20170630-1` (목록번호 자체가 2단 하이픈 포함).
4. **초성 검색 범위 제한.** 품명·보관장소 안에서만, 필드 경계 교차 매칭 금지.
   규격(spec)에는 "인천광역시교육청…주문제작"이 섞여 있어 ㅇㅊㄱ 오탐이 실측됐다
   (12건→5건 오탐 발견 후 수정, 회귀 테스트 추가).
5. **HWPX는 불용결정조서 양식으로 전면 교체 (2026-12-11).** 구 사진대장(12열+사진) 생성기는
   `assets/불용결정조서(직업부).hwpx.hwpx`로 교체됐다. kordoc(`bun x kordoc`)으로 양식을
   파싱·프로필 추출해 확인한 구조(15열, 장부가액 단가/금액 2단 헤더, 열 너비 합 75077,
   테두리 borderFill 3/5/6/7/8/9, charPr 9)를 그대로 쓴다: 헤더 XML·제목/금액단위 문단·
   표 헤더 2행·secPr·표 틀은 템플릿에서 verbatim으로 가져오고, `rowCnt`와 표 높이만
   갱신해 데이터 행(15셀)만 새로 조립한다. 제목 괄호는 메타 부서명으로 교체(없으면 양식
   기본값 유지). 사진 열이 없어 사진 BLOB은 읽지 않고(속도·용량 이득), `photo_only`는
   사진 보유 여부 필터로만 동작한다. 데이터 행 문단에는 `hp:linesegarray`를 만들지 않는다
   (한글이 재계산; 헤더 행은 양식 캐시 그대로). 값 매핑은 `disposal_values()` 참고:
   분류번호/품명/규격/수량/취득일자/물품상태(대장 진행상태 우선)/불용사유(비고)/
   불용결정일자(메타 일자, 없으면 생성일)/보관기관명(실제장소 우선)/처분의견(메타, 없으면
   불용대상="폐기"), 단가는 단가 열이 없으면 금액÷수량으로 도출, 사용용도는 DB 필드가
   없어 공란(한글에서 기입), 회계구분은 메타 입력값. 100건 분할 유지.
   kordoc 검증 중 표 뒤 suffix 오프셋 버그(`</hp:tbl>` 길이 9를 8로 잘라 stray `>`가
   본문에 남던 문제)를 찾아 수정했다 — 회귀 단언을 e2e에 추가함.
6. **AI 파이프라인.** QR(rqrr)·파일명 판별·EXIF 군집·Levenshtein은 실동작.
   OCR은 **PP-OCRv5 모바일 ONNX**(det `pp-ocrv5_mobile_det.onnx` 4.6MB +
   한글 rec `korean_pp-ocrv5_mobile_rec.onnx` 12.8MB + `ppocrv5_korean_dict.txt`)를
   `oar-ocr` crate(ONNX Runtime CPU, exe 정적 링크 — 별도 DLL 불필요)로 추론한다.
   모델 출처는 PaddlePaddle 공식 가중치의 ONNX 변환본(oar-ocr 릴리스 미러, Apache-2.0)이며
   `scripts/download_models.ps1`이 SHA-256을 고정 검증한다. 판독 순서: QR 정확 매칭 우선,
   없으면 OCR. ONNX 세션은 디렉터리별 프로세스 공용 캐시(`batch.rs` OCR_CACHE)라
   앱2 서버가 요청마다 엔진을 새로 만들어도 구축은 1회만 든다. 모델 탐색:
   `SCHOOL_MODELS_DIR` > exe 옆 `models/` > `./models`. 모델 부재/로드 실패 시
   QR 폴백 + 검수 큐 (없는 모델로 인식한 척하지 않는다). YOLOE 탐지는 미연결이며
   스티커 판별은 파일명 휴리스틱이 담당한다.
   - 부수 수정(2026-12-11): `parse_exif`가 kamadak `display_as()`의
     하이픈 변환("2026-12-11 …")을 콜론 형식으로 파싱해 **모든 사진의 EXIF 시각이
     None이 되던 버그**를 원본 ASCII 값 파싱으로 수정(`parse_exif_datetime` 단위 테스트 추가).
7. **서버는 axum(tokio).** Slint 호스트와 CLI `serve`가 같은 라우터를 쓴다.
   PIN 미설정 시 무인증, 설정 시 `X-Pin` 헤더(또는 `?pin=`) 요구. 사진 업로드·OCR은
   블로킹 워커에서 처리해 async 런타임을 막지 않는다. 활동 로그는 std mpsc 채널로
   Slint UI 타이머가 폴링한다.
8. **모바일 웹 클라이언트는 별도 빌드 없이 서버에 임베드** (`include_str!`).
   카메라 촬영은 `<input capture="environment">` (모바일 브라우저 표준 영상과 호환),
   HTTPS는 사용자가 Tailscale Serve로 제공 (서버 UI에 주소·QR·명령어 안내).
9. **품명 연관·의미 유사 검색 (`Db::suggest_names`, `Db::search`, `semantic.rs`).**
   문자 n-gram 인덱스(정규화·공백무시 초성·대표 규격) + 내장 한국어 유의어 사전(`PRIMARY_CONCEPT_GROUPS`)에
   선택적 CPU ONNX 의미 임베딩(`multilingual-e5-small` INT8, `scripts/download_models.ps1 -WithEmbed`,
   `semantic_embeddings` 테이블 캐시)을 결합한다. `NameIndex`는 `PRAGMA data_version`으로
   프로세스 간 DB 변경을 감지해 자동 갱신한다. `search()`는 정확 결과가 있을 때도 의미 유사 물품을
   `related_rows`로 함께 반환하며, 정확 결과가 0건일 때만 연관 물품을 본 목록으로 노출한다.

## 4. 구 앱에서 이관할 때 유지한 검증 기준

- 엑셀 2,364건, 검색 '예취기' 3건, 기관명 '인천광역시교육청 미추홀학교' 자동 탐지.
- HWPX 구조: mimetype 첫 엔트리(STORE), 불용결정조서 표(`hp:tr` 3행/셀 31개 for 1건),
  사진 없음(pic 0, BinData 없음), XML 선언 1개, 가로 pagePr·표 너비 75077 보존.
  (한글 열림 확인은 여전히 미검증 — §6. kordoc validate/profile/render로 대체 검증)

## 5. 검증 기록 (2026-12-11 ~ 2026-12-13, 이 PC)

- **실제 현장 사진 3장 AI OCR·자동 매칭 & 웹 일괄 업로드 검증 (2026-12-13 추가)**:
  - `assets/example_photo/` 실제 사진 3장 + `물품보유현황(261211).xlsx`(2,364건) 대상:
    1. `TalkMedia_88N5ZWCOq9gr.jpg.jpg` (Canon 근접 스티커) → `44101501-23234323-20200130-1` (`복사기`, `307 전담교사실2`, 99.5%, `스티커근접`) 자동 매칭 (311호 동일기종과 취득일·호수로 정확 분리)
    2. `TalkMedia_4vKgocdsMfmQ.jpg.jpg` (Samsung 프린터 전신 + 소형 세로 은색 스티커) → ROI 확대·대비 보정 후 `43212105-22431443-20170131-1` (`레이저프린터`, `105 교장실`, 95.8%, `물품전체`) 자동 매칭
    3. `TalkMedia_u2S4VUFwb0DH.jpg.jpg` (Epson 검은 프린터 전신 + 소형 세로 은색 스티커) → 12초 내 연속 촬영 군집 경계 분할 + ROI 확대·퍼지 분류번호·취득일·`/303` 호수·`L6270A` 모델·금액 교차검증으로 동일 기종 7대 중 `44101503-24406123-20220303-1` (`다기능복사기`, `303 전공2-3(외식직무실습실1)`, 95.8%, `물품전체`) 자동 매칭
  - `POST /api/batch/analyze` HTTP 통합 테스트: 스티커 사진 자동 매칭 + `disposal_if_eligible` 불용대상 자동 전환 + 동일 사진 중복 차단(`duplicate_skipped`) + 비-스티커 사진 자동 첨부 차단 및 `review_needed` 분기 검증.
  - **교사명 로그인·타교사 중복작업 감지 및 EGM 재검증 수정 (2026-12-13 추가)**:
    - `assets.updated_by` / `assets.inspected_at` / `asset_photos.uploaded_by` 마이그레이션(`ensure_columns`를 `INDEX_DDL` 이전으로 이동해 기존 DB 호환 보장) + 서버측 세션 맵(64자 ASCII hex 쿠키, 한글 교사명 지원) 구현.
    - PIN 미설정 서버에서 교사명만으로 한글 로그인(`POST /api/auth`), 교사별 필터(`내 작업`/`__unworked__`/교사별)·통계(`by_teacher`), 타교사 작업 시 상세 경고·`PATCH` `409 Conflict`·일괄 자동매칭 차단(`conflict_workers`)을 HTTP 통합 테스트 및 실서버 실제 사진 3장으로 검증.
    - EGM 감사 지적 사항 반영: EXIF IFD0(`PRIMARY`) 방향 보호, 50MP 디코더 한도(256MB), `extract_prices` 점 날짜 오탐 차단, `contains_id_with_boundary` 대소문자·유니코드 대시 지원, 미인식 스티커 군집 분리, `web.html` 네이티브 `<label for>` 업로드 버튼·고해상도 검수 확대·모달 포커스 트랩·`standalone` 최종 일괄 집계/DB 전환 메타 초기화/페이지네이션 보정.
  - **ex2 추가 실사진 2장 범용 인식 개선 + `admin`(`123admin`) 로그인 + 웹 HWPX/엑셀 출력 (2026-12-13 추가)**:
    - 한국 조달청 RFID 스티커의 파란 대각선 워터마크를 광학적으로 제거하는 블루 채널 디워터마킹(`dewatermark_blue_rfid`) + 앞 8자리가 긁힘/접힘으로 훼손된 스티커에서도 뒤 8자리 물품식별번호(`item_id_suffixes_8`)로 제품을 복구하는 일반화 매칭 + 치수(`×`)·잡음 호수 필터 + 빈 장소 행 분리 로직 추가.
    - 실제 사진 5장(`example_photo/` 3장 + `ex2/` 2장): DB에 교실까지 유일 식별되는 4장(Canon 307, Samsung 105, Epson 303, ex2 캐비닛 302) 100% 자동 매칭, 대장에 208호가 없고 5개 교실(200/204/205/206/207)이 동일 품목(`56122001-23457416`)인 ex2 실험대는 잘못된 품목(`22115676`)을 제거하고 정확한 5개 교실 후보만 95%+로 상위 추천.
    - `admin` / `123admin` 관리자 로그인(`is_admin` 세션 + 브루트포스 방어) 및 웹 HWPX 불용결정조서(`POST /api/export/hwpx`, 기본 양식 내장·사용자 양식 업로드·100건 초과 ZIP 분할) + 결과 엑셀(`POST /api/export/xlsx`, `작업교사` 열 포함) + 일괄 불용대상 전환 구현.
  - `cargo test --release --workspace` 42/42 전부 통과, `cargo build --release --workspace` 전체 바이너리 빌드 성공.

- **불용결정조서 HWPX + 연관 품명 추천 검증 (2026-12-11 추가)**: 실제 엑셀 2,364건 DB에서
  불용대상 4건으로 CLI `hwpx` 생성 → `bun x kordoc validate` 통과, kordoc 파싱 마크다운이
  양식 견본과 동일한 15열 구조로 읽히고 `profile`의 열 너비·테두리·헤더 셀이 양식과 완전
  일치, `render` PNG에서 제목·2단 헤더·전 셀 텍스트 겹침/잘림 없음 확인. `suggest` 실측:
  오타 `예취미`·초성 `ㅇㅊㄱ` → 예취기 3건, `냉장고` → 냉장냉동겸용장치 32건 (디버그 빌드
  CLI 기준 약 31ms, 최초 인덱스 구축 포함; 서버 프로세스 상주 시 캐시로 수 ms 이하).
  `/api/suggest`도 실서버로 확인. `cargo test --workspace` 전부 통과 (코어 단위 20 + 통합 3).

- **PP-OCRv5 ONNX 연결 검증 (2026-12-11 추가)**: 합성 스티커 3종(깨끗한 본/4° 회전본/카드형,
  QR 없음)으로 `school-cli ocr` 검증 — 관리번호 `21101701-22407315-20170630-1`과
  한글 품명·기관명이 정확히 판독됨. 일괄 스캔(`scan`): EXIF 5초 간격 스티커+외형 사진
  2장이 1군집으로 묶여 자동매칭 1건·첨부 2장·검수 0건 (EXIF 시각 파싱 버그 수정 후).
  서버(`school-cli serve`): `/api/health`에 엔진 상태 표시, `POST /api/ocr`가
  회전 스티커에서 후보 1위 score 1.0(관리번호 완전일치) 반환. 릴리스 워크스페이스
  빌드 성공, `school-standalone.exe`/`school-server.exe` 각 6초 구동 무응답 없음.
  성능(i7-12700T): CLI 1장 OCR 약 0.37초(릴리스, 프로세스 시작+세션 로드 포함).
  격리 폴더에서 exe만으로 OCR 동작 확인(ONNX Runtime 정적 링크, DLL 불필요).

- `cargo test --workspace`: 단위 15 + 통합 3 통과. 통합 테스트가 실제
  `물품보유현황(261211).xlsx`와 `assets/*.hwpx`로 동기화(upsert 재실행 시 전부 갱신 확인)·
  합성 사진 부착·HWPX 구조·결과 엑셀을 검증한다.
- CLI 스모크: init-db(신규 2364/제외 6), 검색 예취기 3건·초성 ㅇㅊㄱ 3건,
  `scan`(합성 QR 스티커 사진 포함 폴더 3장 → 자동매칭 1, 검수 2),
  hwpx 전체 24개 파일(2364건/100건 분할), 결과 엑셀 2364건.
- 서버 스모크(`school-cli serve --pin 1234`): `/` 웹 서빙, PIN 없을 때 401,
  검색 API 3건, QR 이미지 OCR → 후보 1위 관리번호 완전일치(score 1.0),
  사진 업로드→상태변경→썸네일 JPEG→PATCH 전부 성공.
- GUI: 세 앱 모두 빌드 + Slint 컴파일 통과. `school-standalone.exe`를 8초 구동해
  크래시 없이 이벤트 루프 유지 확인. (버튼 클릭 단위 조작·창 렌더링 육안은 미검증)
- 환경 변수: 이 PC의 Defender가 가끔 빌드 스크립트/테스트 exe 실행을 `os error 5`로
  잠시 차단한다. 같은 명령 재시도로 통과했다. 본 저장소 `target/` 대신 임시 폴더를
  `CARGO_TARGET_DIR`로 쓰는 빌드도 가능하다.

## 6. 미검증·미구현 사항 (다음 담당자 우선순위)

1. **[최우선] 한컴오피스 한글에서 생성 HWPX가 정상 열리는지.** kordoc validate·profile·render와
   구조 검사는 통과했으나 실제 한글 열림은 여전히 미검증 (양식 자체를 verbatim 재사용하므로
   위험은 낮다). 깨지면 kordoc 렌더 결과와 `hwpx.rs`의 표 높이 추정부터 비교할 것.
2. **YOLOE 등 객체 탐지 연결 (선택).** PP-OCRv5 OCR은 연결 완료(§3-6).
   스티커/외형 판별은 여전히 파일명 휴리스틱이 담당하므로, 파일명이 무의미한
   카메라 사진(IMG_xxxx)만 있는 현장에서는 판별 정확도가 떨어질 수 있다.
   det 모델이 이미 텍스트 영역을 찾으므로 판별 개선이 필요하면 그 결과를 활용할 것.
3. **실기기 검증**: iOS Safari/Android Chrome에서 Tailscale HTTPS 접속 → 카메라 →
   OCR/업로드 전 과정. 데스크톱 클라이언트·서버 호스트 GUI의 클릭 조작 일체.
4. **실제 스마트폰 사진으로 군집화 실측**: 합성 EXIF 사진(5초 간격 스티커+외형)으로는
   1군집 매칭·동반 귀속까지 확인 완료(§5). 실제 폰 사진(기기별 EXIF 표기 차이)으로
   재확인 필요.
5. **대량 처리 성능**: 스캔 100장+ 실제 사진 처리 시간·메모리, HWPX 100건 분할 생성 시간.
6. GUI 다국어/접근성, 파일 대화상자(rfd) 실동작, 서버 종료 시 그레이스풀 셧다운 확인.

## 7. 현장 사용 요약

1. **앱1 (사무실 PC)**: exe 실행 → 1탭에서 DB 열고 엑셀 동기화 → 2탭에서 사진 폴더
   지정 후 AI 분석 시작 → 3탭에서 검수 큐(후보 클릭 또는 수동 연결) 확정 →
   4탭에서 기관명/일자 입력 후 HWPX·결과 엑셀 생성.
2. **앱2 (현장)**: 서버 PC에서 `school-server.exe` 실행 → DB·PIN 설정 후 시작 →
   화면의 QR을 스마트폰으로 스캔(또는 Tailscale Serve 주소 접속) →
   모바일 웹에서 스티커 인식/검색 첨부로 실시간 반영.
3. 같은 `school_assets.db`를 두 앱이 공유한다. 한쪽이 쓰는 동안 다른 쪽 동시 쓰기는
   WAL이 완화하지만, 가급적 순서를 구분할 것.
