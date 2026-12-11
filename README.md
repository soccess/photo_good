# 스마트 물품실사 — 불용사진대장

단일 HTML 앱: 물품 검색 → 상태 선택 → 카메라 촬영 → SQLite(sql.js) 저장 → DB 백업(.db) → HWPX 보고서 생성.
엑셀 `물품보유현황(261211).xlsx` 2,364건이 HTML에 내장되어 파일 하나로 동작합니다. 자세한 설계·검증 기록은 [`PROGRESS.md`](PROGRESS.md) 참고.

## 접속 주소 (GitHub Pages)

- **메인 페이지: https://soccess.github.io/photo_good/** (`index.html` — 원본 HTML 파일과 동일 내용)
- 원본 파일 직접 접속: https://soccess.github.io/photo_good/%EC%8A%A4%EB%A7%88%ED%8A%B8%EB%AC%BC%ED%92%88%EC%8B%A4%EC%82%AC_%EB%B6%88%EC%9A%A9%EC%82%AC%EC%A7%84%EB%8C%80%EC%9E%A5.html (`스마트물품실사_불용사진대장.html`)

## 파일 구성

| 경로 | 설명 |
|---|---|
| `스마트물품실사_불용사진대장.html` | 최종 배포 파일 1개 (오프라인에서도 동작) |
| `index.html` | Pages 진입점 — 위 파일의 복사본. 재빌드 후 함께 갱신 필요 |
| `물품보유현황(261211).xlsx` | 빌드 입력 원본 엑셀 |
| `assets/` | 빌드 입력 양식 (HWPX 뼈대, 참고 PDF) |
| `build/` | 빌드(`build.mjs`)·템플릿(`src/app_template.html`)·테스트 |
| `PROGRESS.md` | 인수인계 문서 — 설계 결정, 검증 방법, 미검증 사항 |
| `배포안내.md` | GitHub 저장소/Pages 배포 정보 |

## 재빌드

```powershell
cd build
npm.cmd install
node build.mjs   # ../스마트물품실사_불용사진대장.html 재생성
# Pages 갱신용 복사
Copy-Item ..\스마트물품실사_불용사진대장.html ..\index.html -Force
```

## ⚠️ 공개 저장소 주의

이 저장소는 GitHub Pages 배포를 위해 **공개(public)** 로 운영됩니다. HTML에 내장된 물품보유현황 2,364건(품명·보관장소·취득금액 등)이 인터넷에 노출됩니다. 내부 자료 공개가 문제되면 비공개 전환 또는 Pages 비활성화가 필요합니다. 상세 내용은 `배포안내.md` 참고.
