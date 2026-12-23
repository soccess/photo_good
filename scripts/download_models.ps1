<#
.SYNOPSIS
  실측 최적 CPU 한국어 OCR ONNX 모델(PP-OCRv6 small_det + PP-OCRv5 한글 rec + 사전, 약 22.3MB)을 내려받아 models/ 에 배치합니다.

.DESCRIPTION
  서버 앱(school-server)은 exe 옆 models/ 폴더(또는 SCHOOL_MODELS_DIR,
  또는 현재 디렉터리 models/)에서 모델을 찾습니다. 다운로드한 파일은 SHA-256으로
  검증하며, 이미 올바른 파일이 있으면 건너뜁니다.

  모델 출처 (모두 Apache-2.0, 본 프로젝트 실제 학교 RFID 스티커 9종 A/B 실측 기반):
  - det: PaddlePaddle/PP-OCRv6_small_det_onnx (Hmean 84.1%, ~9.4MB — v5 mobile 대비 2배 빠름)
         -HighAccuracy 시 PaddlePaddle/PP-OCRv6_medium_det_onnx (Hmean 86.2%, ~59MB — 4/4 자동매칭, v5 server 대비 12.7배 빠름)
  - rec: korean_pp-ocrv5_mobile_rec.onnx (oar-ocr v0.3.0 미러, ~12.8MB — 파란 RFID 워터마크·표선 라벨 실측 1위)
         (※ 워터마크 없는 깨끗한 인쇄체 문서가 주 용도라면 -CleanPrintRec 로 Beeam9/korean-ppocrv6-small-rec 선택 가능)
  - dict: ppocrv5_korean_dict.txt (11,946자, 한글 11,172음절, v5/v6 공용)

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1
  powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1 -HighAccuracy
  powershell -ExecutionPolicy Bypass -File scripts\download_models.ps1 -HighAccuracy -WithEmbed
#>
[CmdletBinding()]
param(
    # 배치할 폴더. 기본값은 저장소 루트의 models\
    [string]$OutDir = "",
    # 고정밀 텍스트 검출 모델(pp-ocrv6_medium_det.onnx, ~59MB, Hmean 86.2%)도 함께 다운로드
    [switch]$HighAccuracy,
    # 깨끗한 인쇄체 전용 인식기(korean-ppocrv6-small-rec.onnx, 공개 벤치마크 CER 1.19%) 다운로드 (선택)
    [switch]$CleanPrintRec,
    # 레거시 PP-OCRv5 모바일 검출 모델 내려받기 (선택)
    [switch]$LegacyV5,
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

$V5Base = 'https://github.com/GreatV/oar-ocr/releases/download/v0.3.0'
$Files = @(
    if ($LegacyV5) {
        @{ Name = 'pp-ocrv5_mobile_det.onnx'; Url = "$V5Base/pp-ocrv5_mobile_det.onnx"; Sha256 = '1eb7b4f7ab657ebd1c66d5f79bca7497f29768a2e3c15e52daecbba1a8e4a039' }
    } else {
        @{ Name = 'pp-ocrv6_small_det.onnx';  Url = 'https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/main/inference.onnx'; Sha256 = 'd73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e' }
    }
    if ($CleanPrintRec) {
        @{ Name = 'korean-ppocrv6-small-rec.onnx'; Url = 'https://huggingface.co/Beeam9/korean-ppocrv6-small-rec/resolve/main/model.onnx'; Sha256 = '22727987388a77f450b1cef20bea435f427d3aca63ed5b52c9fe2687b077e941' }
    } else {
        @{ Name = 'korean_pp-ocrv5_mobile_rec.onnx'; Url = "$V5Base/korean_pp-ocrv5_mobile_rec.onnx"; Sha256 = '2d7ed96308065a86103325d22af07a88c4d06afc009f21602a4882342c0cc054' }
    }
    @{ Name = 'ppocrv5_korean_dict.txt'; Url = "$V5Base/ppocrv5_korean_dict.txt"; Sha256 = 'a88071c68c01707489baa79ebe0405b7beb5cca229f4fc94cc3ef992328802d7' }
)
if ($HighAccuracy) {
    if ($LegacyV5) {
        $Files += @{ Name = 'pp-ocrv5_server_det.onnx'; Url = "$V5Base/pp-ocrv5_server_det.onnx"; Sha256 = '9a910baffbefb807ff2f7bfaa72910e3e470bd17014d798386d87bb46f442839' }
    } else {
        $Files += @{ Name = 'pp-ocrv6_medium_det.onnx'; Url = 'https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_det_onnx/resolve/main/inference.onnx'; Sha256 = 'eb13b44b25bb36f89528b68720af8a61d9cf381176107f465db1757b65d086e1' }
    }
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
Write-Host "OCR: exe 옆 models\ 폴더에 PP-OCRv6 det + 한국어 rec + 사전 3종이 있으면 자동 활성화됩니다."
Write-Host "의미검색: -WithEmbed (또는 -EmbedOnly)로 embed_model.onnx + embed_tokenizer.json 을 받으면 CPU 신경망 의미유사 검색이 자동 활성화됩니다."
