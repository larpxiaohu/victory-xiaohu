# Frame generation tools

Set `XIAOHU_OPTISCALER=1` to recognize an installed OptiScaler and read the FrameGen section of OptiScaler.ini beside victory.exe. The alias is `VICTORY_OPTISCALER`. If OptiScaler requests DLSS-G input and Streamline is available, the runtime selects Streamline unless you explicitly select another backend.

In the settings menu, MFG Unlocker is under **Frame Gen / Performance**, immediately below Frame generation. Its separate switch is `XIAOHU_MFG_UNLOCKER=1`. Both settings default to off. The runtime identifies installed tools by their product or original filename in the version resource. The diagnostic reports the missing runtime filename if Streamline is incomplete.
