<#
.SYNOPSIS
  PP-OCRv5 모바일 ONNX 모델(det+한글 rec+사전, 약 18MB)을 내려받아 models/ 에 배치합니다.

.DESCRIPTION
  앱1(standalone)·앱2(server) 모두 exe 옆 models/ 폴더(또는 SCHOOL_MODELS_DIR,
  또는 현재 디렉터리 models/)에서 모델을 찾습니다. 다운로드한 파일은 SHA-256으로
  검증하며, 이미 올바른 파일이 있으면 건너뜁니다.

  모델 출처: PaddlePaddle PP-OCRv5 mobile 공식 가중치의 ONNX 변환본
  (oar-ocr 프로젝트 릴리스 미러, Apache-2.0). det는 언어 무관, rec는 한국어 전용
  (숫자·영문 포함)으로 스티커의 한글 품명과 관리번호 숫자를 함께 읽습니다.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1
  powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1 -OutDir C:\apps\photo_good\models
#>
[CmdletBinding()]
param(
    # 배치할 폴더. 기본값은 저장소 루트의 models\
    [string]$OutDir = "",
    # 고정밀 서버 텍스트 검출 모델(pp-ocrv5_server_det.onnx, ~84MB)도 함께 다운로드 (복잡한 표·저화질 라벨 인식률 향상)
    [switch]$HighAccuracy,
    # CPU 의미 유사 검색용 초경량 ONNX 임베딩 모델(multilingual-e5-small INT8, ~113MB)도 함께 다운로드
    [switch]$WithEmbed,
    # 의미 임베딩 모델만 다운로드 (OCR 모델 생략)
    [switch]$EmbedOnly
)
$ErrorActionPreference = 'Stop'

if (-not $OutDir) {
    $OutDir = Join-Path (Split-Path $PSScriptRoot -Parent) 'models'
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$Base = 'https://github.com/GreatV/oar-ocr/releases/download/v0.3.0'
$Files = @(
    @{ Name = 'pp-ocrv5_mobile_det.onnx';        Url = "$Base/pp-ocrv5_mobile_det.onnx";        Sha256 = '1eb7b4f7ab657ebd1c66d5f79bca7497f29768a2e3c15e52daecbba1a8e4a039' },
    @{ Name = 'korean_pp-ocrv5_mobile_rec.onnx'; Url = "$Base/korean_pp-ocrv5_mobile_rec.onnx"; Sha256 = '2d7ed96308065a86103325d22af07a88c4d06afc009f21602a4882342c0cc054' },
    @{ Name = 'ppocrv5_korean_dict.txt';         Url = "$Base/ppocrv5_korean_dict.txt";         Sha256 = 'a88071c68c01707489baa79ebe0405b7beb5cca229f4fc94cc3ef992328802d7' }
)
if ($HighAccuracy) {
    $Files += @{ Name = 'pp-ocrv5_server_det.onnx'; Url = "$Base/pp-ocrv5_server_det.onnx"; Sha256 = '9a910baffbefb807ff2f7bfaa72910e3e470bd17014d798386d87bb46f442839' }
}

if (-not $EmbedOnly) {
    foreach ($f in $Files) {
        $dest = Join-Path $OutDir $f.Name
        if ((Test-Path $dest) -and ((Get-FileHash $dest -Algorithm SHA256).Hash.ToLower() -eq $f.Sha256)) {
            Write-Host "skip (이미 있음): $($f.Name)"
            continue
        }
        $part = "$dest.part"
        Write-Host "download: $($f.Name)"
        curl.exe -L --fail -o $part $f.Url
        if ($LASTEXITCODE -ne 0) { throw "다운로드 실패: $($f.Url)" }
        $hash = (Get-FileHash $part -Algorithm SHA256).Hash.ToLower()
        if ($hash -ne $f.Sha256) {
            Remove-Item $part -Force
            throw "SHA-256 불일치: $($f.Name) (받은 값 $hash)"
        }
        Move-Item -Force $part $dest
        Write-Host "ok: $($f.Name) ($((Get-Item $dest).Length) bytes)"
    }
}

if ($WithEmbed -or $EmbedOnly) {
    Write-Host ""
    Write-Host "=== CPU 초경량 의미 유사 검색 모델 (multilingual-e5-small INT8 ONNX) ==="
    $EmbedFiles = @(
        @{ Name = 'embed_model.onnx';     Url = 'https://huggingface.co/Xenova/multilingual-e5-small/resolve/main/onnx/model_quantized.onnx' },
        @{ Name = 'embed_tokenizer.json'; Url = 'https://huggingface.co/Xenova/multilingual-e5-small/resolve/main/tokenizer.json' }
    )
    foreach ($f in $EmbedFiles) {
        $dest = Join-Path $OutDir $f.Name
        if ((Test-Path $dest) -and ((Get-Item $dest).Length -gt 1024)) {
            Write-Host "skip (이미 있음): $($f.Name)"
            continue
        }
        $part = "$dest.part"
        Write-Host "download: $($f.Name) ($($f.Url))"
        curl.exe -L --fail -o $part $f.Url
        if ($LASTEXITCODE -ne 0) {
            if (Test-Path $part) { Remove-Item $part -Force }
            throw "다운로드 실패: $($f.Url)"
        }
        Move-Item -Force $part $dest
        Write-Host "ok: $($f.Name) ($((Get-Item $dest).Length) bytes)"
    }
}

Write-Host ""
Write-Host "완료. 모델 위치: $OutDir"
Write-Host "OCR: exe 옆 models\ 폴더에 PP-OCRv5 3종 파일이 있으면 자동 활성화됩니다."
Write-Host "의미검색: -WithEmbed (또는 -EmbedOnly)로 embed_model.onnx + embed_tokenizer.json 을 받으면 CPU 신경망 의미유사 검색이 자동 활성화됩니다."
