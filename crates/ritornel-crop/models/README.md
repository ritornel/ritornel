# Face detection model

`face_detection_yunet_2026may.onnx` is YuNet, a small face detector, as the [OpenCV Model Zoo](https://github.com/opencv/opencv_zoo/tree/main/models/face_detection_yunet) publishes it. It finds where faces are. It doesn't recognise or compare them.

- **Source:** <https://github.com/opencv/opencv_zoo/raw/main/models/face_detection_yunet/face_detection_yunet_2026may.onnx>
- **SHA-256:** `ebafce4e3c118d6554634be5c27ab333b4c047a9a8c3faf1d7cf93101c22f0f0`, which a test checks.
- **Licence:** MIT, copyright 2020 Shiqi Yu. The text is in [`LICENSE`](LICENSE).
- **Training data:** YuNet was trained on [WIDER FACE](http://shuoyang1213.me/WIDERFACE/), a dataset whose own terms are non-commercial. OpenCV distributes the trained model under MIT, and Ritornel follows that precedent. No picture from the dataset is here.

A different model gives different boxes and scores. To replace it, measure the thresholds and the box calibration in `src/geometry.rs` again and raise `CROP_RULE_VERSION`.
