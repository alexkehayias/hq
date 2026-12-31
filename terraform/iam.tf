resource "aws_iam_user" "s3_rw" {
  name = var.iam_user_name
}

data "aws_iam_policy_document" "s3_rw" {
  statement {
    sid    = "ListBucket"
    effect = "Allow"

    actions = [
      "s3:ListBucket",
      "s3:GetBucketLocation",
      "s3:ListBucketMultipartUploads",
    ]

    resources = [aws_s3_bucket.this.arn]
  }

  statement {
    sid    = "ReadWriteObjects"
    effect = "Allow"

    actions = [
      "s3:GetObject",
      "s3:GetObjectVersion",
      "s3:PutObject",
      "s3:DeleteObject",
      "s3:DeleteObjectVersion",
      "s3:AbortMultipartUpload",
      "s3:ListMultipartUploadParts",
    ]

    resources = ["${aws_s3_bucket.this.arn}/*"]
  }
}

resource "aws_iam_user_policy" "s3_rw" {
  name   = "${var.iam_user_name}-s3-rw"
  user   = aws_iam_user.s3_rw.name
  policy = data.aws_iam_policy_document.s3_rw.json
}

resource "aws_iam_access_key" "s3_rw" {
  user = aws_iam_user.s3_rw.name
}
