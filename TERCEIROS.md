# Componentes de terceiros

Nada disto vem dentro do programa. Cada um é baixado da página oficial, só quando a função é ligada, e conferido antes de usar.

| Componente | Para que serve | Licença |
|---|---|---|
| [FFmpeg](https://ffmpeg.org) (compilação FFmpeg-Builds, LGPL) | Clipes e gravação | LGPL |
| [PresentMon](https://github.com/GameTechDev/PresentMon) | FPS no overlay de jogo | MIT |
| [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) | Temperaturas no overlay de jogo | MPL-2.0 |

Dentro do programa vai só a descrição da interface do codificador de vídeo da NVIDIA, tirada do projeto [nvidia-video-codec-sdk](https://github.com/ViliamVadocz/nvidia-video-codec-sdk) (© 2023 Viliam Vadocz, licença MIT, em `src/nvenc/LICENSE`). O codificador em si já faz parte do driver da placa.
